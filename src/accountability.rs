// Ported from Signal Fish Server v0.4.0 native reference client
// (50b28a9a13dc2b99d301bfb2482c5fd6f768a2e8). Rate-limited unsupported-format
// advisories synced from 522c9c6ba10f171957f49abda434d3c37425748d; coalesced
// ranges from 970be936c8438a892be987257604fe073ae73564.
//! Client-side protocol-v3 delivery accountability.

use std::collections::{BTreeMap, BTreeSet};

use crate::protocol::{
    DeliveryClass, DeliveryCountersByClass, DeliveryGap, DeliveryGapReason, DeliveryReportPayload,
    GameDataEncoding, LatestDeliveryCounters, PlayerId, PlayerInfo, ReliableDeliveryCounters,
    SenderWatermark, VolatileDeliveryCounters, DELIVERY_REPORT_MAX_GAPS,
};
use crate::{ErrorCode, ServerMessage};

// Resource bounds for long sessions fed by a hostile or pathologically
// churning server (issue #166). Every bound classifies overflow as server
// misbehavior through the ordinary delivery-accountability diagnostics, and
// every enforcing site validates before mutating state, so a refused frame
// leaves the machine untouched.

/// Maximum simultaneously unresolved incarnation announcements tracked for
/// one sender. Legitimate reconnect churn retires instantly (`final_seq == 0`)
/// or advances watermarks, pruning announcements; only churn that never
/// delivers data and never completes retirement accumulates toward this bound.
const MAX_ANNOUNCED_EPOCHS_PER_SENDER: usize = 16;

/// Maximum simultaneously uncovered departed incarnations retained for one
/// sender. Retirement completes whenever terminal coverage is explainable;
/// retaining more than this many uncovered terminals per sender means the
/// server keeps leaving incarnations whose tails it never explains.
const MAX_DEPARTED_SENDERS_PER_PLAYER: usize = 16;

/// Maximum total exact gap ranges retained across all senders while awaiting
/// matching data, retirement, or a room reset. One report carries at most
/// [`DELIVERY_REPORT_MAX_GAPS`] ranges, so legitimate loss patterns drain far
/// below this ceiling between reports.
const MAX_TOTAL_PENDING_GAPS: usize = 1024;

#[derive(Debug, Clone, Copy)]
struct SenderProgress {
    epoch: u32,
    /// Last sequence already delivered or outside this recipient's obligation.
    last_seq: u64,
}

#[derive(Debug, Clone, Copy)]
struct RelayStatsSnapshot {
    interval_ms: u64,
    sent_to_you: u64,
    dropped_for_you: u64,
    backpressure_events: u64,
}

#[derive(Debug, Clone, Copy)]
struct DepartedSender {
    final_seq: u64,
}

/// Whether validated game data still belongs to the application-visible
/// incarnation or is trailing data overtaken by priority lifecycle control.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GameDataDisposition {
    Apply,
    Stale,
}

/// Stateful validator for server-stamped relay delivery.
#[derive(Debug, Clone)]
pub struct DeliveryAccountability {
    protocol_v3: bool,
    senders: BTreeMap<PlayerId, SenderProgress>,
    announced_epochs: BTreeMap<PlayerId, BTreeSet<u32>>,
    stale_senders: BTreeSet<PlayerId>,
    departed_senders: BTreeMap<(PlayerId, u32), DepartedSender>,
    pending_gaps: BTreeMap<(PlayerId, u32), Vec<DeliveryGap>>,
    unadvised_unsupported_gap: Option<DeliveryGap>,
    counters: Option<DeliveryCountersByClass>,
    last_relay_stats: Option<RelayStatsSnapshot>,
    #[cfg(test)]
    report_sort_passes: usize,
    #[cfg(test)]
    report_retire_passes: usize,
}

impl Default for DeliveryAccountability {
    fn default() -> Self {
        Self::new(true)
    }
}

impl DeliveryAccountability {
    pub fn new(protocol_v3: bool) -> Self {
        Self {
            protocol_v3,
            senders: BTreeMap::new(),
            announced_epochs: BTreeMap::new(),
            stale_senders: BTreeSet::new(),
            departed_senders: BTreeMap::new(),
            pending_gaps: BTreeMap::new(),
            unadvised_unsupported_gap: None,
            counters: None,
            last_relay_stats: None,
            #[cfg(test)]
            report_sort_passes: 0,
            #[cfg(test)]
            report_retire_passes: 0,
        }
    }

    /// Clear room-scoped sender cursors and exact causes. Delivery counters
    /// remain cumulative for the lifetime of the physical connection.
    pub fn reset_room(&mut self) {
        self.senders.clear();
        self.announced_epochs.clear();
        self.stale_senders.clear();
        self.departed_senders.clear();
        self.pending_gaps.clear();
        self.unadvised_unsupported_gap = None;
    }

    /// Start accountability for a new physical connection.
    #[cfg(test)]
    pub fn reset_connection(&mut self) {
        self.reset_room();
        self.counters = None;
        self.last_relay_stats = None;
    }

    /// Establish a fresh room/spectator snapshot from exact recipient-visible
    /// relay baselines.
    pub fn rebaseline_snapshot(&mut self, players: &[PlayerInfo]) -> Result<(), String> {
        let mut senders = BTreeMap::new();
        let mut seen = BTreeSet::new();
        for player in players {
            if !seen.insert(player.id) {
                return Err(format!(
                    "delivery accountability violation: snapshot contains duplicate player {}",
                    player.id
                ));
            }
            match (self.protocol_v3, player.epoch, player.seq) {
                (true, Some(epoch), Some(seq)) => {
                    validate_epoch(player.id, epoch, "snapshot")?;
                    senders.insert(
                        player.id,
                        SenderProgress {
                            epoch,
                            last_seq: seq,
                        },
                    );
                }
                (true, _, _) => {
                    return Err(format!(
                        "delivery accountability violation: v3 snapshot omitted paired epoch/seq baseline for {}",
                        player.id
                    ));
                }
                (false, None, None) => {}
                (false, epoch, seq) => {
                    return Err(format!(
                        "delivery accountability violation: v2 snapshot exposed delivery baseline ({epoch:?}, {seq:?}) for {}",
                        player.id
                    ));
                }
            }
        }
        self.reset_room();
        self.senders = senders;
        Ok(())
    }

    /// Replace room cursors with the authoritative reconnect watermarks.
    pub fn rebaseline_reconnected(
        &mut self,
        players: &[PlayerInfo],
        watermarks: &[SenderWatermark],
    ) -> Result<(), String> {
        let mut snapshot_stamps = BTreeMap::new();
        let mut snapshot_ids = BTreeSet::new();
        for player in players {
            if !snapshot_ids.insert(player.id) {
                return Err(format!(
                    "delivery accountability violation: reconnect snapshot contains duplicate player {}",
                    player.id
                ));
            }
            match (self.protocol_v3, player.epoch, player.seq) {
                (true, Some(epoch), Some(seq)) => {
                    validate_epoch(player.id, epoch, "reconnect snapshot")?;
                    snapshot_stamps.insert(player.id, (epoch, seq));
                }
                (true, _, _) => {
                    return Err(format!(
                        "delivery accountability violation: v3 reconnect snapshot omitted paired epoch/seq baseline for {}",
                        player.id
                    ));
                }
                (false, None, None) => {}
                (false, epoch, seq) => {
                    return Err(format!(
                        "delivery accountability violation: v2 reconnect snapshot exposed delivery baseline ({epoch:?}, {seq:?}) for {}",
                        player.id
                    ));
                }
            }
        }
        if !self.protocol_v3 {
            if watermarks.is_empty() {
                self.reset_room();
                return Ok(());
            }
            return Err(
                "delivery accountability violation: v2 Reconnected exposed sender_watermarks"
                    .to_string(),
            );
        }
        let mut seen = BTreeSet::new();
        let mut senders = BTreeMap::new();
        for watermark in watermarks {
            validate_epoch(watermark.player_id, watermark.epoch, "reconnect watermark")?;
            if !seen.insert(watermark.player_id) {
                return Err(format!(
                    "delivery accountability violation: duplicate reconnect watermark for {}",
                    watermark.player_id
                ));
            }
            match snapshot_stamps.get(&watermark.player_id) {
                Some(stamp) if *stamp == (watermark.epoch, watermark.seq) => {}
                Some((epoch, seq)) => {
                    return Err(format!(
                        "delivery accountability violation: reconnect watermark ({}, {}) for {} disagrees with snapshot ({epoch}, {seq})",
                        watermark.epoch, watermark.seq, watermark.player_id
                    ));
                }
                None => {
                    return Err(format!(
                        "delivery accountability violation: reconnect watermark names {} outside the room snapshot",
                        watermark.player_id
                    ));
                }
            }
            senders.insert(
                watermark.player_id,
                SenderProgress {
                    epoch: watermark.epoch,
                    last_seq: watermark.seq,
                },
            );
        }
        if seen != snapshot_ids {
            return Err(format!(
                "delivery accountability violation: reconnect watermarks do not cover the current room snapshot (watermarks={seen:?}, snapshot={snapshot_ids:?})"
            ));
        }
        self.reset_room();
        self.senders = senders;
        Ok(())
    }

    /// Record a live player incarnation boundary. Replayed/snapshot duplicates
    /// of an as-yet-unobserved epoch are idempotent.
    pub fn note_player_joined(&mut self, player: &PlayerInfo) -> Result<(), String> {
        self.note_epoch(player.id, player.epoch, player.seq, "PlayerJoined")
    }

    pub fn note_player_reconnected(
        &mut self,
        player_id: PlayerId,
        epoch: Option<u32>,
    ) -> Result<(), String> {
        self.note_epoch(player_id, epoch, epoch.map(|_| 0), "PlayerReconnected")
    }

    /// Whether a stamped game-data frame from `from_player` repeats or
    /// precedes one this connection already accepted: an earlier epoch, or a
    /// `seq` at or below the last one of the current epoch. A pure read:
    /// [`record_game_data`](Self::record_game_data) then refuses the stamp,
    /// so a stateful decoder can skip such a frame before validation.
    pub(crate) fn is_replayed_game_data(
        &self,
        from_player: PlayerId,
        epoch: u32,
        seq: u64,
    ) -> bool {
        self.protocol_v3
            && self.senders.get(&from_player).is_some_and(|progress| {
                epoch < progress.epoch || (epoch == progress.epoch && seq <= progress.last_seq)
            })
    }

    /// Whether a reconnect repeats the current protocol-v3 incarnation.
    ///
    /// The caller still validates the frame; a duplicate only suppresses the
    /// notification so consumers do not receive a second reconnect callback.
    /// Protocol v2 carries no epoch, so its repeats cannot be distinguished.
    pub(crate) fn is_duplicate_reconnect(&self, player_id: PlayerId, epoch: Option<u32>) -> bool {
        if !self.protocol_v3 {
            return false;
        }
        let Some(epoch) = epoch else {
            return false;
        };
        self.senders
            .get(&player_id)
            .is_some_and(|progress| progress.epoch == epoch)
            || self
                .announced_epochs
                .get(&player_id)
                .is_some_and(|announced| announced.contains(&epoch))
    }

    pub fn note_player_left(
        &mut self,
        player_id: PlayerId,
        epoch: Option<u32>,
        final_seq: Option<u64>,
    ) -> Result<(), String> {
        if !self.protocol_v3 {
            return if epoch.is_none() && final_seq.is_none() {
                Ok(())
            } else {
                Err("delivery accountability violation: v2 PlayerLeft exposed terminal delivery watermark fields".to_string())
            };
        }

        let (epoch, final_seq) = match (epoch, final_seq) {
            (Some(epoch), Some(final_seq)) => (epoch, final_seq),
            _ => return Err("delivery accountability violation: v3 PlayerLeft omitted epoch/final_seq terminal watermark".to_string()),
        };
        validate_epoch(player_id, epoch, "PlayerLeft")?;
        let progress = self.senders.get(&player_id).copied().ok_or_else(|| {
            format!(
                "delivery accountability violation: PlayerLeft terminal watermark names unknown sender {player_id}"
            )
        })?;
        if epoch < progress.epoch {
            return Err(format!(
                "delivery accountability violation: PlayerLeft epoch {epoch} for {player_id} moved backward from {}",
                progress.epoch
            ));
        }
        if epoch > progress.epoch
            && !self
                .announced_epochs
                .get(&player_id)
                .is_some_and(|announced| announced.contains(&epoch))
        {
            return Err(format!(
                "delivery accountability violation: PlayerLeft for {player_id} used unannounced epoch {epoch}"
            ));
        }
        if epoch == progress.epoch && final_seq < progress.last_seq {
            return Err(format!(
                "delivery accountability violation: PlayerLeft final_seq {final_seq} for {player_id} moved backward from {}",
                progress.last_seq
            ));
        }
        if let Some(existing) = self.departed_senders.get(&(player_id, epoch)) {
            if existing.final_seq != final_seq {
                return Err(format!(
                    "delivery accountability violation: PlayerLeft terminal watermark changed for {player_id} epoch {epoch}"
                ));
            }
        }
        if self
            .departed_senders
            .keys()
            .any(|(sender, terminal_epoch)| *sender == player_id && *terminal_epoch > epoch)
        {
            return Err(format!(
                "delivery accountability violation: PlayerLeft terminal epoch {epoch} for {player_id} arrived after a newer leave"
            ));
        }
        if self
            .pending_gaps
            .get(&(player_id, epoch))
            .is_some_and(|gaps| gaps.iter().any(|gap| gap.to_seq > final_seq))
        {
            return Err(format!(
                "delivery accountability violation: gap report for {player_id} extends beyond PlayerLeft final_seq {final_seq}"
            ));
        }
        if !self.departed_senders.contains_key(&(player_id, epoch))
            && self.departed_count(player_id) >= MAX_DEPARTED_SENDERS_PER_PLAYER
        {
            return Err(format!(
                "delivery accountability violation: PlayerLeft terminal epoch {epoch} for {player_id} exceeds the {MAX_DEPARTED_SENDERS_PER_PLAYER} uncovered departure bound"
            ));
        }
        self.departed_senders
            .insert((player_id, epoch), DepartedSender { final_seq });
        self.stale_senders.insert(player_id);
        self.try_retire_departed(player_id, epoch)
    }

    /// Whether a `PlayerLeft` terminal for this incarnation still waits for
    /// its frames and gaps to cover `final_seq`.
    pub(crate) fn holds_departed(&self, player_id: PlayerId, epoch: u32) -> bool {
        self.departed_senders.contains_key(&(player_id, epoch))
    }

    /// Whether any incarnation of this sender is still tracked.
    pub(crate) fn tracks_sender(&self, player_id: PlayerId) -> bool {
        self.senders.contains_key(&player_id)
    }

    /// Number of unresolved departed incarnations retained for one player.
    fn departed_count(&self, player_id: PlayerId) -> usize {
        self.departed_senders
            .range((player_id, u32::MIN)..=(player_id, u32::MAX))
            .count()
    }

    /// Accept an optional rate-limited unsupported-format advisory only after
    /// a causal exact report. The boolean identifies
    /// Error(UnsupportedGameDataFormat).
    pub fn observe_server_message(
        &mut self,
        is_unsupported_format_error: bool,
    ) -> Result<(), String> {
        if !self.protocol_v3 {
            return Ok(());
        }
        if is_unsupported_format_error && self.unadvised_unsupported_gap.take().is_none() {
            return Err("delivery accountability violation: Error(UnsupportedGameDataFormat) lacked a prior causal DeliveryReport".to_string());
        }
        Ok(())
    }

    /// A terminal socket outcome ends the observable stream, so no
    /// supplemental error is required after the final report.
    pub fn observe_terminal(&mut self) {
        self.unadvised_unsupported_gap = None;
    }

    pub fn record_relay_stats(
        &mut self,
        interval_ms: u64,
        sent_to_you: u64,
        dropped_for_you: u64,
        backpressure_events: u64,
    ) -> Result<(), String> {
        if !self.protocol_v3 {
            return Err(
                "delivery accountability violation: v2 connection received RelayStats".to_string(),
            );
        }
        if interval_ms == 0 {
            return Err(
                "delivery accountability violation: RelayStats interval_ms must be positive"
                    .to_string(),
            );
        }

        let next = RelayStatsSnapshot {
            interval_ms,
            sent_to_you,
            dropped_for_you,
            backpressure_events,
        };
        if let Some(previous) = self.last_relay_stats {
            if next.interval_ms != previous.interval_ms {
                return Err(format!(
                    "delivery accountability violation: RelayStats interval_ms changed within one connection (previous={}, next={})",
                    previous.interval_ms, next.interval_ms
                ));
            }
            if next.sent_to_you < previous.sent_to_you
                || next.dropped_for_you < previous.dropped_for_you
                || next.backpressure_events < previous.backpressure_events
            {
                return Err(
                    "delivery accountability violation: cumulative RelayStats counters moved backward"
                        .to_string(),
                );
            }
        }
        self.last_relay_stats = Some(next);
        Ok(())
    }

    fn note_epoch(
        &mut self,
        player_id: PlayerId,
        epoch: Option<u32>,
        seq: Option<u64>,
        source: &str,
    ) -> Result<(), String> {
        let (epoch, seq) = match (self.protocol_v3, epoch, seq) {
            (true, Some(epoch), Some(seq)) => (epoch, seq),
            (true, _, _) => {
                return Err(format!(
                    "delivery accountability violation: v3 {source} omitted paired epoch/seq baseline for {player_id}"
                ));
            }
            (false, None, None) => return Ok(()),
            (false, epoch, seq) => {
                return Err(format!(
                    "delivery accountability violation: v2 {source} exposed delivery baseline ({epoch:?}, {seq:?}) for {player_id}"
                ));
            }
        };
        validate_epoch(player_id, epoch, source)?;
        let Some(previous) = self.senders.get(&player_id) else {
            self.senders.insert(
                player_id,
                SenderProgress {
                    epoch,
                    last_seq: seq,
                },
            );
            self.stale_senders.remove(&player_id);
            return Ok(());
        };
        if previous.epoch == epoch && !self.stale_senders.contains(&player_id) {
            return Ok(());
        }
        if epoch <= previous.epoch {
            return Err(format!(
                "delivery accountability violation: {source} epoch {epoch} for {player_id} is not newer than {}",
                previous.epoch
            ));
        }
        let announced = self.announced_epochs.entry(player_id).or_default();
        if announced.contains(&epoch) {
            return Ok(());
        }
        if announced.last().is_some_and(|latest| epoch <= *latest) {
            return Err(format!(
                "delivery accountability violation: {source} epoch {epoch} for {player_id} is not newer than announced epochs {announced:?}"
            ));
        }
        if announced.len() >= MAX_ANNOUNCED_EPOCHS_PER_SENDER {
            return Err(format!(
                "delivery accountability violation: {source} epoch {epoch} for {player_id} exceeds the {MAX_ANNOUNCED_EPOCHS_PER_SENDER} unresolved announcement bound"
            ));
        }
        announced.insert(epoch);
        self.stale_senders.insert(player_id);
        Ok(())
    }

    /// Record one causally prior exact gap report and its cumulative counters.
    pub fn record_report(&mut self, report: &DeliveryReportPayload) -> Result<(), String> {
        if !self.protocol_v3 {
            return Err(
                "delivery accountability violation: v2 connection received DeliveryReport"
                    .to_string(),
            );
        }
        if report.gaps.len() > DELIVERY_REPORT_MAX_GAPS {
            return Err(format!(
                "delivery accountability violation: DeliveryReport contains {} gap ranges, limit is {DELIVERY_REPORT_MAX_GAPS}",
                report.gaps.len()
            ));
        }
        let outstanding_gaps = self.outstanding_gaps();
        if outstanding_gaps.saturating_add(report.gaps.len()) <= MAX_TOTAL_PENDING_GAPS {
            return self.apply_report(report);
        }
        // Near the bound, a report can still fit: when it covers the tail of
        // a departed sender, the retirement drops that sender's ranges. Apply
        // it to a copy, and keep the copy only when the ranges left fit. A
        // refused report leaves this state unchanged.
        let mut projected = self.clone();
        projected.apply_report(report)?;
        let left = projected.outstanding_gaps();
        if left > MAX_TOTAL_PENDING_GAPS {
            return Err(format!(
                "delivery accountability violation: DeliveryReport would exceed the {MAX_TOTAL_PENDING_GAPS} exact-gap retention bound ({outstanding_gaps} outstanding plus {} new; {left} left after retirement)",
                report.gaps.len()
            ));
        }
        *self = projected;
        Ok(())
    }

    /// The exact gap ranges retained across all senders.
    fn outstanding_gaps(&self) -> usize {
        self.pending_gaps
            .values()
            .fold(0usize, |total, gaps| total.saturating_add(gaps.len()))
    }

    /// Validate and apply one report whose size checks passed.
    fn apply_report(&mut self, report: &DeliveryReportPayload) -> Result<(), String> {
        let previous = self.counters.unwrap_or_default();
        validate_monotonic_counters(previous, report.per_class)?;

        // Validate the whole report before mutating state, including ranges
        // that overlap another range in this same report.
        let mut report_ranges: BTreeMap<(PlayerId, u32), Vec<(u64, u64)>> = BTreeMap::new();
        let mut causal_counts = [0u64; 4];
        let mut unsupported_gap = None;
        for gap in &report.gaps {
            self.validate_gap(gap)?;
            let count = gap
                .to_seq
                .checked_sub(gap.from_seq)
                .and_then(|length| length.checked_add(1))
                .ok_or_else(|| {
                    "delivery accountability violation: exact gap length overflowed".to_string()
                })?;
            let index = match gap.reason {
                DeliveryGapReason::LatestSuperseded => 0,
                DeliveryGapReason::LatestDroppedFull => 1,
                DeliveryGapReason::VolatileDropped => 2,
                // The server coalesces consecutive undeliverable omissions so
                // one report may contain multiple unsupported-format ranges,
                // and each range may span multiple sequences (server issue
                // #212). `validate_gap`, the overlap check below, and the
                // counter-delta comparison still enforce exactness.
                DeliveryGapReason::UnsupportedFormat => {
                    unsupported_gap = Some(gap.clone());
                    3
                }
            };
            let causal_count = causal_counts.get_mut(index).ok_or_else(|| {
                "delivery accountability violation: internal gap category index".to_string()
            })?;
            *causal_count = causal_count.checked_add(count).ok_or_else(|| {
                "delivery accountability violation: causal gap count overflowed".to_string()
            })?;
            let ranges = report_ranges
                .entry((gap.from_player, gap.epoch))
                .or_default();
            if ranges
                .iter()
                .any(|(from, to)| gap.from_seq <= *to && *from <= gap.to_seq)
            {
                return Err(format!(
                    "delivery accountability violation: overlapping/duplicate gap {}..={} for {} epoch {} in one report",
                    gap.from_seq, gap.to_seq, gap.from_player, gap.epoch
                ));
            }
            ranges.push((gap.from_seq, gap.to_seq));
        }
        // `validate_monotonic_counters` already rejected backward movement, so
        // these subtractions are total; `checked_sub` keeps that invariant
        // machine-checked instead of relying on the adjacent validation.
        let delta = |next: u64, prior: u64| {
            next.checked_sub(prior).ok_or_else(|| {
                "delivery accountability violation: cumulative per-class counters moved backward"
                    .to_string()
            })
        };
        let reliable_unsupported = delta(
            report.per_class.reliable.unsupported_format,
            previous.reliable.unsupported_format,
        )?;
        let latest_unsupported = delta(
            report.per_class.latest.unsupported_format,
            previous.latest.unsupported_format,
        )?;
        let volatile_unsupported = delta(
            report.per_class.volatile.unsupported_format,
            previous.volatile.unsupported_format,
        )?;
        let unsupported_delta = reliable_unsupported
            .checked_add(latest_unsupported)
            .and_then(|sum| sum.checked_add(volatile_unsupported))
            .ok_or_else(|| {
                "delivery accountability violation: unsupported-format delta overflowed".to_string()
            })?;
        let counter_deltas = [
            delta(
                report.per_class.latest.superseded,
                previous.latest.superseded,
            )?,
            delta(
                report.per_class.latest.dropped_full,
                previous.latest.dropped_full,
            )?,
            delta(report.per_class.volatile.dropped, previous.volatile.dropped)?,
            unsupported_delta,
        ];
        if counter_deltas != causal_counts {
            return Err(format!(
                "delivery accountability violation: loss counter deltas {counter_deltas:?} do not match exact gap units {causal_counts:?}"
            ));
        }
        for gap in &report.gaps {
            let gaps = self
                .pending_gaps
                .entry((gap.from_player, gap.epoch))
                .or_default();
            gaps.push(gap.clone());
        }
        // `report_ranges` already holds one entry per sender/epoch from
        // validation, so reuse its keys instead of allocating a second group
        // map. Each affected pending list is sorted once.
        for key in report_ranges.keys() {
            #[cfg(test)]
            {
                self.report_sort_passes = self.report_sort_passes.saturating_add(1);
            }
            if let Some(gaps) = self.pending_gaps.get_mut(key) {
                // Ties are impossible: equal `from_seq` ranges overlap and were
                // already rejected, so the unstable sort is fully deterministic.
                gaps.sort_unstable_by_key(|candidate| candidate.from_seq);
            }
        }
        if unsupported_gap.is_some() {
            // Arm causality from an unsupported-format range regardless of its
            // position in a potentially mixed-reason report.
            self.unadvised_unsupported_gap = unsupported_gap;
        }
        self.counters = Some(report.per_class);
        for gap in &report.gaps {
            let key = (gap.from_player, gap.epoch);
            // `report_ranges` is already allocated by validation. Removing a
            // key on its first report occurrence preserves the old per-gap
            // retirement order without a second set or a quadratic scan.
            if report_ranges.remove(&key).is_none() {
                continue;
            }
            #[cfg(test)]
            {
                self.report_retire_passes = self.report_retire_passes.saturating_add(1);
            }
            self.try_retire_departed(gap.from_player, gap.epoch)?;
        }
        Ok(())
    }

    /// Validate and advance one received GameData stamp.
    pub fn record_game_data(
        &mut self,
        from_player: PlayerId,
        seq: Option<u64>,
        epoch: Option<u32>,
        class: Option<DeliveryClass>,
        key: Option<u32>,
    ) -> Result<GameDataDisposition, String> {
        if !self.protocol_v3 {
            if seq.is_none() && epoch.is_none() && class.is_none() && key.is_none() {
                return Ok(GameDataDisposition::Apply);
            }
            return Err(format!(
                "delivery accountability violation: v2 GameData from {from_player} exposed v3 metadata (seq={seq:?}, epoch={epoch:?}, class={class:?}, key={key:?})"
            ));
        }
        validate_class_key(class, key)?;
        let (seq, epoch) = match (seq, epoch) {
            (None, None) => {
                return Err(
                    "delivery accountability violation: v3 GameData omitted its seq/epoch stamp"
                        .to_string(),
                );
            }
            (Some(seq), Some(epoch)) => (seq, epoch),
            _ => {
                return Err(format!(
                    "delivery accountability violation: GameData from {from_player} must carry seq and epoch together (seq={seq:?}, epoch={epoch:?})"
                ));
            }
        };
        if seq == 0 || epoch == 0 {
            return Err(format!(
                "delivery accountability violation: GameData from {from_player} has non-positive stamp ({epoch}, {seq})"
            ));
        }

        let progress = self.senders.get(&from_player).copied().ok_or_else(|| {
            format!(
                "delivery accountability violation: GameData from {from_player} arrived before a room/lifecycle baseline"
            )
        })?;
        if epoch < progress.epoch {
            return Err(format!(
                "delivery accountability violation: GameData from {from_player} moved backward to epoch {epoch} from {}",
                progress.epoch
            ));
        }
        if epoch > progress.epoch
            && !self
                .announced_epochs
                .get(&from_player)
                .is_some_and(|announced| announced.contains(&epoch))
        {
            return Err(format!(
                "delivery accountability violation: GameData from {from_player} used unannounced epoch {epoch} after {}",
                progress.epoch
            ));
        }
        if let Some(terminal) = self.departed_senders.get(&(from_player, epoch)) {
            if seq > terminal.final_seq {
                return Err(format!(
                    "delivery accountability violation: GameData from {from_player} advanced beyond PlayerLeft terminal ({epoch}, {})",
                    terminal.final_seq
                ));
            }
        }

        let gap_key = (from_player, epoch);
        let transitioned = epoch > progress.epoch;
        if transitioned {
            let older_terminals: Vec<_> = self
                .departed_senders
                .keys()
                .filter_map(|(sender, terminal_epoch)| {
                    (*sender == from_player && *terminal_epoch < epoch).then_some(*terminal_epoch)
                })
                .collect();
            for terminal_epoch in older_terminals {
                self.try_retire_departed(from_player, terminal_epoch)?;
            }
            if self
                .departed_senders
                .keys()
                .any(|(sender, terminal_epoch)| *sender == from_player && *terminal_epoch < epoch)
            {
                return Err(format!(
                    "delivery accountability violation: GameData from {from_player} advanced to epoch {epoch} before older PlayerLeft tails retired"
                ));
            }
            self.consume_exact_gap(gap_key, 1, seq)?;
            self.pending_gaps.retain(|(sender, pending_epoch), _gaps| {
                *sender != from_player || *pending_epoch >= epoch
            });
        } else {
            let last_seq = progress.last_seq;
            if seq <= last_seq {
                return Err(format!(
                        "delivery accountability violation: duplicate/backward GameData from {from_player} epoch {epoch}: {seq} after {last_seq}"
                    ));
            }
            let expected = last_seq.checked_add(1).ok_or_else(|| {
                    format!(
                        "delivery accountability violation: sequence overflow after {last_seq} from {from_player} epoch {epoch}"
                    )
                })?;
            self.consume_exact_gap(gap_key, expected, seq)?;
        }
        self.senders.insert(
            from_player,
            SenderProgress {
                epoch,
                last_seq: seq,
            },
        );
        if transitioned {
            let mut no_newer_announcement = true;
            if let Some(announced) = self.announced_epochs.get_mut(&from_player) {
                announced.retain(|announced_epoch| *announced_epoch > epoch);
                no_newer_announcement = announced.is_empty();
            }
            if no_newer_announcement && !self.departed_senders.contains_key(&(from_player, epoch)) {
                self.stale_senders.remove(&from_player);
            }
        }
        let stale = self.departed_senders.contains_key(&(from_player, epoch))
            || self
                .announced_epochs
                .get(&from_player)
                .is_some_and(|announced| {
                    announced
                        .iter()
                        .any(|announced_epoch| *announced_epoch > epoch)
                });
        let disposition = if stale {
            GameDataDisposition::Stale
        } else {
            GameDataDisposition::Apply
        };
        self.try_retire_departed(from_player, epoch)?;
        Ok(disposition)
    }

    fn validate_gap(&self, gap: &DeliveryGap) -> Result<(), String> {
        if gap.epoch == 0 || gap.from_seq == 0 || gap.to_seq < gap.from_seq {
            return Err(format!(
                "delivery accountability violation: invalid exact gap for {}: epoch {}, range {}..={}",
                gap.from_player, gap.epoch, gap.from_seq, gap.to_seq
            ));
        }
        let progress = self.senders.get(&gap.from_player).ok_or_else(|| {
            format!(
                "delivery accountability violation: gap report names unknown sender {}",
                gap.from_player
            )
        })?;
        if gap.epoch < progress.epoch {
            return Err(format!(
                "delivery accountability violation: gap report for {} moved backward to epoch {} from {}",
                gap.from_player, gap.epoch, progress.epoch
            ));
        }
        if gap.epoch > progress.epoch
            && !self
                .announced_epochs
                .get(&gap.from_player)
                .is_some_and(|announced| announced.contains(&gap.epoch))
        {
            return Err(format!(
                "delivery accountability violation: gap report for {} used unannounced epoch {} after {}",
                gap.from_player, gap.epoch, progress.epoch
            ));
        }
        if let Some(terminal) = self.departed_senders.get(&(gap.from_player, gap.epoch)) {
            if gap.to_seq > terminal.final_seq {
                return Err(format!(
                    "delivery accountability violation: gap report for {} extends beyond PlayerLeft terminal ({}, {})",
                    gap.from_player, gap.epoch, terminal.final_seq
                ));
            }
        }
        if progress.epoch == gap.epoch && gap.from_seq <= progress.last_seq {
            return Err(format!(
                "delivery accountability violation: gap {}..={} for {} epoch {} was reported after data at or beyond its start",
                gap.from_seq, gap.to_seq, gap.from_player, gap.epoch
            ));
        }
        if self
            .pending_gaps
            .get(&(gap.from_player, gap.epoch))
            .is_some_and(|pending| {
                pending.iter().any(|existing| {
                    gap.from_seq <= existing.to_seq && existing.from_seq <= gap.to_seq
                })
            })
        {
            return Err(format!(
                "delivery accountability violation: overlapping/duplicate gap {}..={} for {} epoch {}",
                gap.from_seq, gap.to_seq, gap.from_player, gap.epoch
            ));
        }
        Ok(())
    }

    fn consume_exact_gap(
        &mut self,
        key: (PlayerId, u32),
        expected: u64,
        received: u64,
    ) -> Result<(), String> {
        let Some(gaps) = self.pending_gaps.get_mut(&key) else {
            if received == expected {
                return Ok(());
            }
            return Err(format!(
                "delivery accountability violation: unexplained gap for {} epoch {}: expected {expected}, received {received}",
                key.0, key.1
            ));
        };
        if received == expected {
            if gaps
                .iter()
                .any(|gap| gap.from_seq <= received && received <= gap.to_seq)
            {
                return Err(format!(
                    "delivery accountability violation: prior gap report for {} epoch {} includes delivered seq {received}",
                    key.0, key.1
                ));
            }
            return Ok(());
        }

        let mut next = expected;
        let mut consumed = 0usize;
        for (index, gap) in gaps.iter().enumerate() {
            if gap.from_seq != next || gap.to_seq >= received {
                break;
            }
            next = gap.to_seq.checked_add(1).ok_or_else(|| {
                format!(
                    "delivery accountability violation: gap range overflow for {} epoch {}",
                    key.0, key.1
                )
            })?;
            consumed = index.saturating_add(1);
            if next == received {
                break;
            }
        }
        if next != received {
            // Sequence stamps start at 1, so the last missing sequence is
            // `received - 1`; saturation is unreachable for validated stamps.
            return Err(format!(
                "delivery accountability violation: prior exact reports do not cover {} epoch {} gap {expected}..={}",
                key.0,
                key.1,
                received.saturating_sub(1)
            ));
        }
        // The prefix is fully explained, but the delivered sequence itself
        // must not be covered by the next retained range. Without this guard,
        // a range that starts exactly at `received` is accepted after its
        // prefix has been consumed (issue #296). Reject before draining so a
        // refused frame leaves every range and the sender progress untouched.
        if gaps
            .get(consumed)
            .is_some_and(|following| following.from_seq <= received)
        {
            return Err(format!(
                "delivery accountability violation: prior gap report for {} epoch {} includes delivered seq {received}",
                key.0, key.1
            ));
        }
        gaps.drain(..consumed);
        if gaps.is_empty() {
            self.pending_gaps.remove(&key);
        }
        Ok(())
    }

    fn try_retire_departed(&mut self, player_id: PlayerId, epoch: u32) -> Result<(), String> {
        let Some(terminal) = self.departed_senders.get(&(player_id, epoch)).copied() else {
            return Ok(());
        };
        let Some(progress) = self.senders.get(&player_id).copied() else {
            return Ok(());
        };

        let mut next = if terminal.final_seq == 0 || progress.epoch < epoch {
            1
        } else if progress.epoch == epoch {
            let last_seq = progress.last_seq;
            if last_seq >= terminal.final_seq {
                self.retire_departed(player_id, epoch);
                return Ok(());
            }
            // Guarded above: last_seq < terminal.final_seq, so the successor
            // still fits; `checked_add` keeps that invariant machine-checked.
            last_seq.checked_add(1).ok_or_else(|| {
                format!(
                    "delivery accountability violation: sender {player_id} sequence overflow before PlayerLeft epoch {epoch}"
                )
            })?
        } else {
            return Err(format!(
                "delivery accountability violation: sender {player_id} advanced beyond its unresolved PlayerLeft epoch {}",
                epoch
            ));
        };

        let key = (player_id, epoch);
        let gaps = self
            .pending_gaps
            .get(&key)
            .map(Vec::as_slice)
            .unwrap_or(&[]);
        let mut consumed = 0usize;
        let mut covered = terminal.final_seq == 0;
        for (index, gap) in gaps.iter().enumerate() {
            if next > terminal.final_seq {
                break;
            }
            if gap.from_seq != next || gap.to_seq > terminal.final_seq {
                return Ok(());
            }
            consumed = index.saturating_add(1);
            if gap.to_seq == terminal.final_seq {
                covered = true;
                break;
            }
            next = gap.to_seq.checked_add(1).ok_or_else(|| {
                format!(
                    "delivery accountability violation: gap range overflow for {player_id} epoch {epoch}"
                )
            })?;
        }
        if !covered {
            return Ok(());
        }
        if consumed > 0 {
            let remove_key = {
                let Some(gaps) = self.pending_gaps.get_mut(&key) else {
                    return Err(
                        "delivery accountability violation: pending gap state disappeared"
                            .to_string(),
                    );
                };
                gaps.drain(..consumed);
                gaps.is_empty()
            };
            if remove_key {
                self.pending_gaps.remove(&key);
            }
        }
        self.retire_departed(player_id, epoch);
        Ok(())
    }

    fn retire_departed(&mut self, player_id: PlayerId, epoch: u32) {
        self.departed_senders.remove(&(player_id, epoch));
        self.pending_gaps.remove(&(player_id, epoch));
        if let Some(announced) = self.announced_epochs.get_mut(&player_id) {
            announced.remove(&epoch);
            if announced.is_empty() {
                self.announced_epochs.remove(&player_id);
            }
        }
        let has_terminal = self
            .departed_senders
            .keys()
            .any(|(sender, _epoch)| *sender == player_id);
        if !has_terminal && !self.announced_epochs.contains_key(&player_id) {
            self.senders.remove(&player_id);
            self.stale_senders.remove(&player_id);
            // Full retirement leaves no live incarnation: any pending range
            // still keyed to this player belongs to a retired incarnation and
            // must never explain or reject a future epoch-reuse incarnation.
            self.pending_gaps
                .retain(|(sender, _epoch), _gaps| *sender != player_id);
        }
    }
}

/// Validate the protocol's delivery class/key pairing.
pub fn validate_class_key(class: Option<DeliveryClass>, key: Option<u32>) -> Result<(), String> {
    match (class, key) {
        (None | Some(DeliveryClass::Reliable | DeliveryClass::Volatile), None)
        | (Some(DeliveryClass::Latest), Some(_)) => Ok(()),
        _ => Err(format!(
            "delivery accountability violation: invalid received class/key combination ({class:?}, {key:?})"
        )),
    }
}

fn validate_epoch(player_id: PlayerId, epoch: u32, source: &str) -> Result<(), String> {
    if epoch == 0 {
        return Err(format!(
            "delivery accountability violation: {source} advertised epoch 0 for {player_id}"
        ));
    }
    Ok(())
}

fn validate_monotonic_counters(
    previous: DeliveryCountersByClass,
    next: DeliveryCountersByClass,
) -> Result<(), String> {
    let reliable = |value: ReliableDeliveryCounters| {
        [value.delivered, value.abandoned, value.unsupported_format]
    };
    let latest = |value: LatestDeliveryCounters| {
        [
            value.delivered,
            value.superseded,
            value.dropped_full,
            value.abandoned,
            value.unsupported_format,
        ]
    };
    let volatile = |value: VolatileDeliveryCounters| {
        [
            value.delivered,
            value.dropped,
            value.abandoned,
            value.unsupported_format,
        ]
    };
    let monotonic = reliable(previous.reliable)
        .into_iter()
        .zip(reliable(next.reliable))
        .chain(latest(previous.latest).into_iter().zip(latest(next.latest)))
        .chain(
            volatile(previous.volatile)
                .into_iter()
                .zip(volatile(next.volatile)),
        )
        .all(|(before, after)| after >= before);
    if !monotonic {
        return Err(format!(
            "delivery accountability violation: cumulative per-class counters moved backward (previous={previous:?}, next={next:?})"
        ));
    }
    Ok(())
}

/// Validate one decoded server message and advance accountability state.
pub(crate) fn validate_server_message(
    state: &mut DeliveryAccountability,
    message: &ServerMessage,
) -> Result<GameDataDisposition, String> {
    let unsupported = matches!(
        message,
        ServerMessage::Error {
            error_code: Some(ErrorCode::UnsupportedGameDataFormat),
            ..
        }
    );
    state.observe_server_message(unsupported)?;
    match message {
        ServerMessage::RoomJoined(payload) => {
            state.rebaseline_snapshot(&payload.current_players)?;
        }
        ServerMessage::SpectatorJoined(payload) => {
            state.rebaseline_snapshot(&payload.current_players)?;
        }
        ServerMessage::Reconnected(payload) => {
            state.rebaseline_reconnected(&payload.current_players, &payload.sender_watermarks)?;
        }
        ServerMessage::PlayerJoined { player } => state.note_player_joined(player)?,
        ServerMessage::PlayerLeft {
            player_id,
            epoch,
            final_seq,
        } => state.note_player_left(*player_id, *epoch, *final_seq)?,
        ServerMessage::PlayerReconnected {
            player_id, epoch, ..
        } => {
            state.note_player_reconnected(*player_id, *epoch)?;
        }
        ServerMessage::GameData {
            from_player,
            seq,
            epoch,
            class,
            key,
            ..
        } => return state.record_game_data(*from_player, *seq, *epoch, *class, *key),
        ServerMessage::GameDataBinary {
            from_player,
            seq,
            epoch,
            class,
            key,
            ..
        } => {
            // A legacy binary frame has no class field and is always
            // reliable. A compact frame carries its own class and key.
            let class = class
                .or_else(|| (seq.is_some() || epoch.is_some()).then_some(DeliveryClass::Reliable));
            return state.record_game_data(*from_player, *seq, *epoch, class, *key);
        }
        ServerMessage::DeliveryReport(report) => state.record_report(report)?,
        ServerMessage::RelayStats {
            interval_ms,
            sent_to_you,
            dropped_for_you,
            backpressure_events,
        } => state.record_relay_stats(
            *interval_ms,
            *sent_to_you,
            *dropped_for_you,
            *backpressure_events,
        )?,
        _ => {}
    }
    Ok(GameDataDisposition::Apply)
}

/// Validate transport-frame representation before advancing delivery state.
pub(crate) fn validate_server_frame(
    state: &mut DeliveryAccountability,
    message: &ServerMessage,
    negotiated_encoding: GameDataEncoding,
    physical_binary_frame: bool,
) -> Result<GameDataDisposition, String> {
    let mismatch = match message {
        // JSON-origin relays remain text GameData for every recipient format.
        // The negotiated encoding controls physical binary acceptance and the
        // binary envelope's embedded encoding, not ordinary JSON sends.
        ServerMessage::GameData { .. } => physical_binary_frame,
        ServerMessage::GameDataBinary { encoding, .. } => {
            !physical_binary_frame
                || negotiated_encoding == GameDataEncoding::Json
                || *encoding != negotiated_encoding
        }
        _ => false,
    };
    if mismatch {
        // Still consume any pending adjacency obligation for this typed frame,
        // but do not advance sender sequence state for a wrongly represented
        // application payload.
        state.observe_server_message(false)?;
        return Err(format!(
            "delivery accountability violation: game-data frame representation did not match negotiated {negotiated_encoding:?} encoding"
        ));
    }
    validate_server_message(state, message)
}

/// Reject a physical binary frame before attempting to decode it when JSON
/// representation was negotiated.
pub(crate) fn validate_physical_binary_allowed(
    state: &mut DeliveryAccountability,
    negotiated_encoding: GameDataEncoding,
) -> Result<(), String> {
    if negotiated_encoding != GameDataEncoding::Json {
        return Ok(());
    }
    state.observe_server_message(false)?;
    Err(
        "delivery accountability violation: physical binary frame representation did not match negotiated Json encoding"
            .to_string(),
    )
}

#[cfg(test)]
#[allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::todo,
    clippy::unimplemented,
    clippy::indexing_slicing
)]
mod tests {
    use crate::protocol::{
        DeliveryGapReason, LatestDeliveryCounters, ReliableDeliveryCounters,
        VolatileDeliveryCounters,
    };

    use super::*;

    fn id(value: u128) -> PlayerId {
        PlayerId::from_u128(value)
    }

    fn player(player_id: PlayerId, epoch: u32) -> PlayerInfo {
        PlayerInfo {
            id: player_id,
            name: "sender".to_string(),
            is_authority: false,
            is_ready: false,
            connected_at: "1970-01-01T00:00:00Z".parse().unwrap(),
            connection_info: None,
            epoch: Some(epoch),
            seq: Some(0),
            sender_index: None,
            game_data_codecs: None,
            game_data_format: None,
        }
    }

    fn player_at(player_id: PlayerId, epoch: u32, seq: u64) -> PlayerInfo {
        PlayerInfo {
            seq: Some(seq),
            ..player(player_id, epoch)
        }
    }

    fn counters(seed: u64) -> DeliveryCountersByClass {
        DeliveryCountersByClass {
            reliable: ReliableDeliveryCounters {
                delivered: seed,
                abandoned: 0,
                unsupported_format: 0,
            },
            latest: LatestDeliveryCounters {
                delivered: seed,
                superseded: 0,
                dropped_full: 0,
                abandoned: 0,
                unsupported_format: 0,
            },
            volatile: VolatileDeliveryCounters {
                delivered: seed,
                dropped: 0,
                abandoned: 0,
                unsupported_format: 0,
            },
        }
    }

    fn counters_with_superseded(count: u64) -> DeliveryCountersByClass {
        let mut value = counters(0);
        value.latest.superseded = count;
        value
    }

    fn counters_with_unsupported(count: u64) -> DeliveryCountersByClass {
        let mut value = counters(0);
        value.reliable.unsupported_format = count;
        value
    }

    fn unsupported_gap(sender: PlayerId, seq: u64) -> DeliveryGap {
        unsupported_gap_range(sender, seq, seq)
    }

    fn unsupported_gap_range(sender: PlayerId, from_seq: u64, to_seq: u64) -> DeliveryGap {
        DeliveryGap {
            from_player: sender,
            epoch: 1,
            from_seq,
            to_seq,
            reason: DeliveryGapReason::UnsupportedFormat,
        }
    }

    fn gap(sender: PlayerId, from_seq: u64, to_seq: u64) -> DeliveryGap {
        gap_at_epoch(sender, 1, from_seq, to_seq)
    }

    fn gap_at_epoch(sender: PlayerId, epoch: u32, from_seq: u64, to_seq: u64) -> DeliveryGap {
        DeliveryGap {
            from_player: sender,
            epoch,
            from_seq,
            to_seq,
            reason: DeliveryGapReason::LatestSuperseded,
        }
    }

    #[test]
    fn report_batches_sort_and_retirement_per_sender_epoch() {
        let sender_a = id(1);
        let sender_b = id(2);
        let sender_c = id(3);
        let sender_d = id(4);
        let mut state = DeliveryAccountability::default();
        for sender in [sender_a, sender_b] {
            state.note_player_joined(&player_at(sender, 1, 0)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap();
            state.note_player_joined(&player_at(sender, 2, 0)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(2), None, None)
                .unwrap();
        }
        for sender in [sender_c, sender_d] {
            state.note_player_joined(&player_at(sender, 1, 0)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap();
        }
        let mut per_class = counters(0);
        per_class.latest.superseded = 2;
        per_class.latest.dropped_full = 2;
        per_class.volatile.dropped = 2;
        per_class.reliable.unsupported_format = 2;
        let gap = |sender, epoch, from_seq, to_seq, reason| DeliveryGap {
            from_player: sender,
            epoch,
            from_seq,
            to_seq,
            reason,
        };
        let gaps = vec![
            gap(sender_a, 2, 2, 2, DeliveryGapReason::LatestSuperseded),
            gap(sender_a, 2, 4, 4, DeliveryGapReason::LatestDroppedFull),
            gap(sender_b, 2, 2, 2, DeliveryGapReason::LatestSuperseded),
            gap(sender_b, 2, 4, 4, DeliveryGapReason::LatestDroppedFull),
            gap(sender_c, 1, 2, 2, DeliveryGapReason::VolatileDropped),
            gap(sender_c, 1, 4, 4, DeliveryGapReason::UnsupportedFormat),
            gap(sender_d, 1, 2, 2, DeliveryGapReason::VolatileDropped),
            gap(sender_d, 1, 4, 4, DeliveryGapReason::UnsupportedFormat),
        ];
        state
            .record_report(&DeliveryReportPayload { per_class, gaps })
            .unwrap();
        assert_eq!(
            state.report_sort_passes, 4,
            "each sender/epoch sorts once per report"
        );
        assert_eq!(
            state.report_retire_passes, 4,
            "each sender/epoch retires once per report"
        );
    }

    #[test]
    fn class_key_validation_is_data_driven() {
        let cases = [
            (None, None, true),
            (Some(DeliveryClass::Reliable), None, true),
            (Some(DeliveryClass::Volatile), None, true),
            (Some(DeliveryClass::Latest), Some(7), true),
            (None, Some(7), false),
            (Some(DeliveryClass::Reliable), Some(7), false),
            (Some(DeliveryClass::Volatile), Some(7), false),
            (Some(DeliveryClass::Latest), None, false),
        ];
        for (class, key, valid) in cases {
            assert_eq!(
                validate_class_key(class, key).is_ok(),
                valid,
                "{class:?}/{key:?}"
            );
        }
    }

    #[test]
    fn only_prior_exact_ranges_authorize_a_gap() {
        let sender = id(1);
        let mut valid = DeliveryAccountability::default();
        valid.note_player_joined(&player(sender, 1)).unwrap();
        valid
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();
        valid
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(2),
                gaps: vec![gap(sender, 2, 3)],
            })
            .unwrap();
        valid
            .record_game_data(sender, Some(4), Some(1), None, None)
            .unwrap();

        for (name, reports, next_seq) in [
            ("missing", Vec::new(), 3),
            ("incomplete", vec![gap(sender, 2, 2)], 4),
            ("overreaching", vec![gap(sender, 2, 4)], 4),
        ] {
            let mut state = DeliveryAccountability::default();
            state.note_player_joined(&player(sender, 1)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap();
            if !reports.is_empty() {
                state
                    .record_report(&DeliveryReportPayload {
                        per_class: counters_with_superseded(
                            reports
                                .iter()
                                .map(|gap| gap.to_seq - gap.from_seq + 1)
                                .sum(),
                        ),
                        gaps: reports,
                    })
                    .unwrap();
            }
            assert!(
                state
                    .record_game_data(sender, Some(next_seq), Some(1), None, None)
                    .is_err(),
                "{name} exact cause must fail"
            );
        }
    }

    #[test]
    fn covered_delivery_after_an_explained_prefix_is_rejected_and_recovers_exactly() {
        let sender = id(21);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(4),
                gaps: vec![gap(sender, 2, 2), gap(sender, 3, 5)],
            })
            .unwrap();

        for covered in [3_u64, 4, 5] {
            let error = state
                .record_game_data(sender, Some(covered), Some(1), None, None)
                .expect_err("a delivered sequence covered by a retained range must be rejected");
            assert!(
                error.contains("delivery accountability violation"),
                "covered {covered}: {error}"
            );
            let ranges = state
                .pending_gaps
                .get(&(sender, 1))
                .expect("rejection must preserve every retained range");
            assert_eq!(ranges.len(), 2, "covered {covered}: ranges preserved");
            assert_eq!(
                state.senders.get(&sender).unwrap().last_seq,
                1,
                "covered {covered}: sender progress preserved"
            );
        }

        // Rejection must not consume the explained prefix, so the next valid
        // delivery still drains both exact ranges.
        assert_eq!(
            state
                .record_game_data(sender, Some(6), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
        assert!(state.pending_gaps.is_empty());
    }

    #[test]
    fn covered_delivery_is_rejected_when_reports_are_split() {
        let sender = id(22);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: vec![gap(sender, 2, 2)],
            })
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(4),
                gaps: vec![gap(sender, 3, 5)],
            })
            .unwrap();

        let error = state
            .record_game_data(sender, Some(3), Some(1), None, None)
            .expect_err("split reports must not excuse a covered delivery");
        assert!(
            error.contains("prior gap report for") && error.contains("includes delivered seq 3"),
            "{error}"
        );
        assert_eq!(
            state.pending_gaps.get(&(sender, 1)).unwrap().len(),
            2,
            "split rejection must preserve both ranges"
        );
        assert_eq!(state.senders.get(&sender).unwrap().last_seq, 1);

        assert_eq!(
            state
                .record_game_data(sender, Some(6), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
        assert!(state.pending_gaps.is_empty());
    }

    #[test]
    fn covered_delivery_is_rejected_for_announced_epochs_and_departed_tails() {
        let sender = id(23);

        let mut announced = DeliveryAccountability::default();
        announced.note_player_joined(&player(sender, 1)).unwrap();
        announced.note_player_reconnected(sender, Some(2)).unwrap();
        announced
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(4),
                gaps: vec![gap_at_epoch(sender, 2, 1, 1), gap_at_epoch(sender, 2, 2, 4)],
            })
            .unwrap();
        let error = announced
            .record_game_data(sender, Some(2), Some(2), None, None)
            .expect_err("an announced epoch must reject a covered delivery");
        assert!(
            error.contains("prior gap report for") && error.contains("includes delivered seq 2"),
            "{error}"
        );
        assert_eq!(announced.senders.get(&sender).unwrap().epoch, 1);
        assert_eq!(announced.pending_gaps.get(&(sender, 2)).unwrap().len(), 2);
        assert_eq!(
            announced
                .record_game_data(sender, Some(5), Some(2), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
        assert!(announced.pending_gaps.is_empty());

        let mut departed = DeliveryAccountability::default();
        departed.note_player_joined(&player(sender, 1)).unwrap();
        departed.note_player_left(sender, Some(1), Some(5)).unwrap();
        departed
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(4),
                gaps: vec![gap(sender, 1, 1), gap(sender, 2, 4)],
            })
            .unwrap();
        let error = departed
            .record_game_data(sender, Some(2), Some(1), None, None)
            .expect_err("a departed tail must reject a covered delivery");
        assert!(
            error.contains("prior gap report for") && error.contains("includes delivered seq 2"),
            "{error}"
        );
        assert_eq!(departed.senders.get(&sender).unwrap().last_seq, 0);
        assert_eq!(departed.pending_gaps.get(&(sender, 1)).unwrap().len(), 2);
        assert_eq!(
            departed
                .record_game_data(sender, Some(5), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Stale
        );
        assert!(departed.pending_gaps.is_empty());
        assert!(departed.departed_senders.is_empty());
    }

    #[test]
    fn dropped_full_and_volatile_gap_reasons_align_with_their_counter_buckets() {
        // Every gap reason must sum into its own counter bucket: a bucket
        // swap (or a dropped mapping arm) would corrupt server loss
        // accounting validation, so both `LatestDroppedFull` and
        // `VolatileDropped` are pinned in the accepted pairing and against
        // a wrong-bucket pairing.
        for (reason, fill_bucket) in [
            (
                DeliveryGapReason::LatestDroppedFull,
                (|c: &mut DeliveryCountersByClass, n: u64| c.latest.dropped_full = n)
                    as fn(&mut DeliveryCountersByClass, u64),
            ),
            (
                DeliveryGapReason::VolatileDropped,
                (|c: &mut DeliveryCountersByClass, n: u64| c.volatile.dropped = n)
                    as fn(&mut DeliveryCountersByClass, u64),
            ),
        ] {
            let sender = id(1);

            // Accepted pairing: the causal gap count lands in its own bucket.
            let mut state = DeliveryAccountability::default();
            state.note_player_joined(&player(sender, 1)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap();
            let mut bucket_counters = counters(0);
            fill_bucket(&mut bucket_counters, 2);
            state
                .record_report(&DeliveryReportPayload {
                    per_class: bucket_counters,
                    gaps: vec![DeliveryGap {
                        from_player: sender,
                        epoch: 1,
                        from_seq: 2,
                        to_seq: 3,
                        reason,
                    }],
                })
                .unwrap_or_else(|error| panic!("{reason:?} pairing must be accepted: {error}"));
            // The covered range authorizes the next sequence.
            state
                .record_game_data(sender, Some(4), Some(1), None, None)
                .unwrap_or_else(|error| {
                    panic!("{reason:?} coverage must authorize seq 4: {error}")
                });

            // Wrong-bucket pairing: the same gap units reported against a
            // different bucket must violate.
            let mut state = DeliveryAccountability::default();
            state.note_player_joined(&player(sender, 1)).unwrap();
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap();
            let mut bucket_counters = counters(0);
            bucket_counters.latest.superseded = 2;
            assert!(
                state
                    .record_report(&DeliveryReportPayload {
                        per_class: bucket_counters,
                        gaps: vec![DeliveryGap {
                            from_player: sender,
                            epoch: 1,
                            from_seq: 2,
                            to_seq: 3,
                            reason,
                        }],
                    })
                    .is_err(),
                "{reason:?} gaps must not validate against another bucket's counters"
            );
        }
    }

    #[test]
    fn same_socket_frontiers_survive_reconnect_watermark_rebaseline() {
        let sender = id(2);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters(2),
                gaps: Vec::new(),
            })
            .unwrap();
        state.record_relay_stats(1_000, 4, 2, 1).unwrap();
        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters(1),
                gaps: Vec::new(),
            })
            .is_err());

        state
            .rebaseline_reconnected(
                &[player_at(sender, 1, 9)],
                &[SenderWatermark {
                    player_id: sender,
                    epoch: 1,
                    seq: 9,
                }],
            )
            .unwrap();
        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters(1),
                gaps: Vec::new(),
            })
            .is_err());
        assert!(state.record_relay_stats(1_000, 3, 2, 1).is_err());
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters(3),
                gaps: Vec::new(),
            })
            .unwrap();
        state.record_relay_stats(1_000, 5, 3, 2).unwrap();
        state
            .record_game_data(sender, Some(10), Some(1), None, None)
            .unwrap();
        assert!(state
            .record_game_data(sender, Some(12), Some(1), None, None)
            .is_err());
    }

    #[test]
    fn same_epoch_lifecycle_is_idempotent_only_while_sender_is_present() {
        let sender = id(3);
        for watermark_seq in [0, 7] {
            let mut state = DeliveryAccountability::default();
            state
                .rebaseline_reconnected(
                    &[player_at(sender, 4, watermark_seq)],
                    &[SenderWatermark {
                        player_id: sender,
                        epoch: 4,
                        seq: watermark_seq,
                    }],
                )
                .unwrap();

            state.note_player_joined(&player(sender, 4)).unwrap();
            state.note_player_reconnected(sender, Some(4)).unwrap();

            state
                .note_player_left(sender, Some(4), Some(watermark_seq + 1))
                .unwrap();
            assert!(state.note_player_joined(&player(sender, 4)).is_err());
            assert!(state.note_player_reconnected(sender, Some(4)).is_err());
        }
    }

    #[test]
    fn overlapping_ranges_in_one_report_are_rejected_atomically() {
        let sender = id(4);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();

        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters(2),
                gaps: vec![gap(sender, 2, 3), gap(sender, 3, 4)],
            })
            .is_err());

        // Neither the counters nor either range from the rejected frame were
        // committed.
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: vec![gap(sender, 2, 2)],
            })
            .unwrap();
        state
            .record_game_data(sender, Some(3), Some(1), None, None)
            .unwrap();
    }

    #[test]
    fn priority_lifecycle_control_does_not_invalidate_queued_old_epoch_data() {
        let sender = id(5);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();

        state.note_player_left(sender, Some(1), Some(2)).unwrap();
        state.note_player_reconnected(sender, Some(2)).unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(2),
                gaps: vec![gap_at_epoch(sender, 2, 1, 2)],
            })
            .unwrap();

        // Old data already queued before priority control still drains first.
        assert_eq!(
            state
                .record_game_data(sender, Some(2), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Stale
        );
        assert_eq!(
            state
                .record_game_data(sender, Some(3), Some(2), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
        assert!(state
            .record_game_data(sender, Some(3), Some(1), None, None)
            .is_err());
        assert!(state
            .record_game_data(sender, Some(1), Some(99), None, None)
            .is_err());
        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters(2),
                gaps: vec![gap_at_epoch(sender, 99, 1, 1)],
            })
            .is_err());

        let mut mismatch = DeliveryAccountability::default();
        mismatch.note_player_joined(&player(sender, 1)).unwrap();
        assert!(mismatch
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: Vec::new(),
            })
            .is_err());
    }

    #[test]
    fn player_left_terminal_retires_delivered_and_exactly_omitted_tails() {
        let sender = id(6);
        let mut snapshot_tail = DeliveryAccountability::default();
        snapshot_tail
            .rebaseline_snapshot(&[player_at(sender, 1, 41)])
            .unwrap();
        snapshot_tail
            .note_player_left(sender, Some(1), Some(43))
            .unwrap();
        for seq in [42, 43] {
            assert_eq!(
                snapshot_tail
                    .record_game_data(sender, Some(seq), Some(1), None, None)
                    .unwrap(),
                GameDataDisposition::Stale
            );
        }
        assert!(snapshot_tail.senders.is_empty());
        assert!(snapshot_tail.departed_senders.is_empty());

        let mut delivered_tail = DeliveryAccountability::default();
        delivered_tail
            .note_player_joined(&player(sender, 1))
            .unwrap();
        delivered_tail
            .record_game_data(sender, Some(1), Some(1), None, None)
            .unwrap();
        delivered_tail
            .note_player_left(sender, Some(1), Some(4))
            .unwrap();
        delivered_tail
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(2),
                gaps: vec![gap(sender, 2, 3)],
            })
            .unwrap();
        assert_eq!(
            delivered_tail
                .record_game_data(sender, Some(4), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Stale
        );
        assert!(delivered_tail
            .record_game_data(sender, Some(5), Some(1), None, None)
            .is_err());

        let mut omitted_tail = DeliveryAccountability::default();
        omitted_tail.note_player_joined(&player(sender, 1)).unwrap();
        omitted_tail
            .note_player_left(sender, Some(1), Some(2))
            .unwrap();
        omitted_tail
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(2),
                gaps: vec![gap(sender, 1, 2)],
            })
            .unwrap();
        assert!(omitted_tail
            .record_game_data(sender, Some(1), Some(1), None, None)
            .is_err());

        let mut beyond = DeliveryAccountability::default();
        beyond.note_player_joined(&player(sender, 1)).unwrap();
        beyond.note_player_left(sender, Some(1), Some(2)).unwrap();
        assert!(beyond
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(3),
                gaps: vec![gap(sender, 1, 3)],
            })
            .is_err());
    }

    #[test]
    fn multiple_overtaking_player_left_epochs_retire_independently() {
        let sender = id(7);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        for epoch in 1..=3 {
            if epoch > 1 {
                state.note_player_reconnected(sender, Some(epoch)).unwrap();
            }
            state
                .note_player_left(sender, Some(epoch), Some(2))
                .unwrap();
        }

        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(2),
                gaps: vec![gap_at_epoch(sender, 2, 1, 2)],
            })
            .unwrap();
        assert_eq!(
            state
                .record_game_data(sender, Some(1), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Stale
        );
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(3),
                gaps: vec![gap_at_epoch(sender, 1, 2, 2)],
            })
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(4),
                gaps: vec![gap_at_epoch(sender, 3, 1, 1)],
            })
            .unwrap();
        assert_eq!(
            state
                .record_game_data(sender, Some(2), Some(3), None, None)
                .unwrap(),
            GameDataDisposition::Stale
        );
        assert!(state.senders.is_empty());
        assert!(state.departed_senders.is_empty());
    }

    /// Seat churn that ends in a full sender retirement (zero terminal at the
    /// newest announced epoch) with a pending exact range from an older
    /// incarnation. Returns the machine and the player id for reuse.
    fn sender_with_orphaned_gap_from_retired_incarnation() -> (DeliveryAccountability, PlayerId) {
        let sender = id(9);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: vec![gap_at_epoch(sender, 1, 1, 1)],
            })
            .unwrap();
        state.note_player_joined(&player(sender, 2)).unwrap();
        state.note_player_left(sender, Some(2), Some(0)).unwrap();
        assert!(state.senders.is_empty());
        // Full retirement drops every range keyed to the departed sender.
        assert!(state.pending_gaps.is_empty());
        // The server reuses epoch value 1 for the rejoining incarnation.
        state.note_player_joined(&player(sender, 1)).unwrap();
        (state, sender)
    }

    #[test]
    fn retired_incarnation_gaps_do_not_authorize_reused_epoch_data() {
        let (mut state, sender) = sender_with_orphaned_gap_from_retired_incarnation();
        let error = state
            .record_game_data(sender, Some(2), Some(1), None, None)
            .expect_err("a dead incarnation's gap must not explain a reused epoch's jump");
        assert!(error.contains("unexplained gap"), "{error}");
    }

    #[test]
    fn retired_incarnation_gaps_do_not_collide_with_reused_epoch_reports() {
        let (mut state, sender) = sender_with_orphaned_gap_from_retired_incarnation();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(3),
                gaps: vec![gap_at_epoch(sender, 1, 1, 2)],
            })
            .expect("a fresh incarnation's causal report must not hit retired ranges");
        assert_eq!(
            state
                .record_game_data(sender, Some(3), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
    }

    #[test]
    fn player_left_terminal_keeps_long_seat_churn_bounded_and_v2_frozen() {
        let mut state = DeliveryAccountability::default();
        for value in 1..=1_024 {
            let sender = id(value);
            state.note_player_joined(&player(sender, 1)).unwrap();
            state.note_player_left(sender, Some(1), Some(0)).unwrap();
        }
        assert!(state.senders.is_empty());
        assert!(state.announced_epochs.is_empty());
        assert!(state.stale_senders.is_empty());
        assert!(state.departed_senders.is_empty());
        assert!(state.pending_gaps.is_empty());

        let mut v2 = DeliveryAccountability::new(false);
        assert!(v2.note_player_left(id(1), None, None).is_ok());
        assert!(v2.note_player_left(id(1), Some(1), Some(0)).is_err());
    }

    #[test]
    fn room_snapshot_allows_a_late_join_baseline_and_reset_forgets_it() {
        let sender = id(3);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 4, 89)])
            .unwrap();
        state
            .record_game_data(sender, Some(90), Some(4), None, None)
            .unwrap();
        state.reset_room();
        assert!(state
            .record_game_data(sender, Some(91), Some(4), None, None)
            .is_err());

        // Room transitions do not reset physical-connection counters.
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters(2),
                gaps: Vec::new(),
            })
            .unwrap();
        state.rebaseline_snapshot(&[]).unwrap();
        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters(1),
                gaps: Vec::new(),
            })
            .is_err());
    }

    #[test]
    fn negotiated_mode_requires_exact_snapshot_and_metadata_shapes() {
        let sender = id(6);
        let mut missing_epoch = player(sender, 1);
        missing_epoch.epoch = None;
        missing_epoch.seq = None;

        let mut v3 = DeliveryAccountability::new(true);
        assert!(v3.rebaseline_snapshot(&[missing_epoch.clone()]).is_err());
        let mut missing_seq = player(sender, 1);
        missing_seq.seq = None;
        assert!(v3.rebaseline_snapshot(&[missing_seq]).is_err());
        assert!(v3
            .rebaseline_reconnected(&[player(sender, 1)], &[])
            .is_err());

        let mut v2 = DeliveryAccountability::new(false);
        v2.rebaseline_snapshot(&[missing_epoch]).unwrap();
        v2.observe_server_message(true).unwrap();
        assert_eq!(
            v2.record_game_data(sender, None, None, None, None).unwrap(),
            GameDataDisposition::Apply
        );
        assert!(v2
            .record_game_data(sender, Some(1), Some(1), None, None)
            .is_err());
        assert!(v2
            .record_report(&DeliveryReportPayload {
                per_class: counters(0),
                gaps: Vec::new(),
            })
            .is_err());
    }

    #[test]
    fn failed_rebaselines_preserve_the_previous_room_state() {
        let sender = id(61);
        let mut snapshot = DeliveryAccountability::default();
        snapshot
            .rebaseline_snapshot(&[player_at(sender, 1, 5)])
            .unwrap();
        assert!(snapshot
            .rebaseline_snapshot(&[player_at(id(62), 1, 0), player_at(id(62), 1, 0),])
            .is_err());
        assert_eq!(
            snapshot
                .record_game_data(sender, Some(6), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );

        let mut reconnect = DeliveryAccountability::default();
        reconnect
            .rebaseline_snapshot(&[player_at(sender, 1, 5)])
            .unwrap();
        assert!(reconnect
            .rebaseline_reconnected(
                &[player_at(id(63), 2, 9)],
                &[SenderWatermark {
                    player_id: id(63),
                    epoch: 2,
                    seq: 8,
                }],
            )
            .is_err());
        assert_eq!(
            reconnect
                .record_game_data(sender, Some(6), Some(1), None, None)
                .unwrap(),
            GameDataDisposition::Apply
        );
    }

    #[test]
    fn cumulative_gap_counters_hold_across_a_256_plus_one_frontier() {
        let sender = id(7);
        let mut state = DeliveryAccountability::default();
        state.note_player_joined(&player(sender, 1)).unwrap();
        let first_frontier: Vec<_> = (0..DELIVERY_REPORT_MAX_GAPS)
            .map(|index| gap(sender, (index as u64) * 2 + 1, (index as u64) * 2 + 1))
            .collect();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(DELIVERY_REPORT_MAX_GAPS as u64),
                gaps: first_frontier,
            })
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(DELIVERY_REPORT_MAX_GAPS as u64 + 1),
                gaps: vec![gap(sender, 513, 513)],
            })
            .unwrap();

        let too_many: Vec<_> = (0..=DELIVERY_REPORT_MAX_GAPS)
            .map(|index| {
                gap(
                    sender,
                    (index as u64) * 2 + 1_001,
                    (index as u64) * 2 + 1_001,
                )
            })
            .collect();
        assert!(state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(DELIVERY_REPORT_MAX_GAPS as u64 * 2 + 2,),
                gaps: too_many,
            })
            .is_err());
    }

    #[test]
    fn snapshot_baseline_validates_only_the_recipient_visible_tail() {
        let sender = id(8);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 1, 90)])
            .unwrap();
        state
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: vec![gap(sender, 92, 92)],
            })
            .unwrap();
        state
            .record_game_data(sender, Some(91), Some(1), None, None)
            .unwrap();
        state
            .record_game_data(sender, Some(93), Some(1), None, None)
            .unwrap();

        let mut pre_baseline = DeliveryAccountability::default();
        pre_baseline
            .rebaseline_snapshot(&[player_at(sender, 1, 90)])
            .unwrap();
        assert!(pre_baseline
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_superseded(1),
                gaps: vec![gap(sender, 89, 89)],
            })
            .is_err());
    }

    #[test]
    fn unsupported_advisory_requires_a_prior_report_but_not_adjacency() {
        let sender = id(9);
        let report = DeliveryReportPayload {
            per_class: counters_with_unsupported(1),
            gaps: vec![unsupported_gap(sender, 1)],
        };

        let mut paired = DeliveryAccountability::default();
        paired.note_player_joined(&player(sender, 1)).unwrap();
        paired.record_report(&report).unwrap();
        paired.observe_server_message(false).unwrap();
        paired.observe_server_message(true).unwrap();
        paired.observe_server_message(false).unwrap();
        assert!(paired.observe_server_message(true).is_err());

        let mut rollover = DeliveryAccountability::default();
        rollover.note_player_joined(&player(sender, 1)).unwrap();
        rollover.record_report(&report).unwrap();
        rollover
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_unsupported(2),
                gaps: vec![unsupported_gap(sender, 2)],
            })
            .unwrap();
        rollover.observe_server_message(true).unwrap();

        let mut room_reset = DeliveryAccountability::default();
        room_reset.note_player_joined(&player(sender, 1)).unwrap();
        room_reset.record_report(&report).unwrap();
        room_reset.reset_room();
        assert!(room_reset.observe_server_message(true).is_err());

        let mut terminal = DeliveryAccountability::default();
        terminal.note_player_joined(&player(sender, 1)).unwrap();
        terminal.record_report(&report).unwrap();
        terminal.observe_terminal();

        // The server can absorb an unsupported range into an already-queued
        // mixed report, so the unsupported range need not be first.
        let mixed_unsupported = unsupported_gap(sender, 7);
        let mut mixed = DeliveryAccountability::default();
        mixed.note_player_joined(&player(sender, 1)).unwrap();
        mixed
            .record_report(&DeliveryReportPayload {
                per_class: {
                    let mut value = counters_with_unsupported(1);
                    value.latest.superseded = 1;
                    value
                },
                gaps: vec![gap(sender, 2, 2), mixed_unsupported.clone()],
            })
            .unwrap();
        assert_eq!(
            mixed.unadvised_unsupported_gap.as_ref(),
            Some(&mixed_unsupported)
        );
        mixed.observe_server_message(true).unwrap();
    }

    #[test]
    fn coalesced_unsupported_ranges_are_accepted_only_when_counters_match() {
        let sender = id(10);
        let coalesced = |count: u64| DeliveryReportPayload {
            per_class: counters_with_unsupported(count),
            gaps: vec![unsupported_gap_range(sender, 4, 6)],
        };

        let mut exact = DeliveryAccountability::default();
        exact.note_player_joined(&player(sender, 1)).unwrap();
        exact.record_report(&coalesced(3)).unwrap();
        exact.observe_server_message(true).unwrap();

        for skewed_count in [2, 4] {
            let mut skewed = DeliveryAccountability::default();
            skewed.note_player_joined(&player(sender, 1)).unwrap();
            assert!(
                skewed.record_report(&coalesced(skewed_count)).is_err(),
                "a {skewed_count}-count report for a 3-sequence range must be rejected"
            );
            assert!(
                skewed.observe_server_message(true).is_err(),
                "a rejected report must not authorize an unsupported-format advisory"
            );
            skewed
                .record_report(&coalesced(3))
                .expect("a rejected report must not commit counters or gap ranges");
            skewed
                .observe_server_message(true)
                .expect("the accepted exact report must authorize its advisory");
        }

        let mut split = DeliveryAccountability::default();
        split.note_player_joined(&player(sender, 1)).unwrap();
        split
            .record_report(&DeliveryReportPayload {
                per_class: counters_with_unsupported(5),
                gaps: vec![
                    unsupported_gap_range(sender, 1, 2),
                    unsupported_gap_range(sender, 7, 9),
                ],
            })
            .unwrap();
        split.observe_server_message(true).unwrap();
    }

    /// Issue #275 decision: the `delivered`/`abandoned` buckets are
    /// monotonicity-checked only. The report carries no evidence structure to
    /// delta-check them against (a delivered frame is by definition not a
    /// gap), the wire contract imposes no other cross-report invariant, and
    /// any admission ceiling would be an arbitrary threshold that
    /// false-rejects conformant high-throughput servers. A hostile server can
    /// poison these buckets so later honest reports regress — deliberate
    /// server-misbehavior diagnostics under the violation policy; the four
    /// delta-checked buckets are equally poisonable through spec-consistent
    /// overshoot, and a fresh client is the documented recovery. Both faces
    /// stay pinned per class and bucket so a semantics change must
    /// consciously update them.
    #[test]
    fn delivered_and_abandoned_buckets_are_monotonicity_checked_only() {
        let poison = || {
            let mut value = counters(u64::MAX);
            value.reliable.abandoned = u64::MAX;
            value.latest.abandoned = u64::MAX;
            value.volatile.abandoned = u64::MAX;
            value
        };
        let mut state = DeliveryAccountability::default();

        // Counter-only shape (no gaps): connection-scoped, roomless-legal
        // since round 76. The absurd single-report jump in every
        // monotonic-only bucket is accepted.
        state
            .record_report(&DeliveryReportPayload {
                per_class: poison(),
                gaps: Vec::new(),
            })
            .unwrap();
        // Equal cumulative values stay monotonic and keep every loss-bucket
        // delta at zero, so the poison is sticky by design.
        state
            .record_report(&DeliveryReportPayload {
                per_class: poison(),
                gaps: Vec::new(),
            })
            .unwrap();

        // A later honest report regressing exactly one of the six
        // monotonic-only buckets (the "true cumulative values" face) is
        // refused as moved backward, independent of class and bucket.
        type Regression = (&'static str, fn(&mut DeliveryCountersByClass));
        let regressions: [Regression; 6] = [
            ("reliable.delivered", |value| value.reliable.delivered = 4),
            ("latest.delivered", |value| value.latest.delivered = 4),
            ("volatile.delivered", |value| value.volatile.delivered = 4),
            ("reliable.abandoned", |value| value.reliable.abandoned = 4),
            ("latest.abandoned", |value| value.latest.abandoned = 4),
            ("volatile.abandoned", |value| value.volatile.abandoned = 4),
        ];
        for (name, regress) in regressions {
            let mut honest = poison();
            regress(&mut honest);
            let error = state
                .record_report(&DeliveryReportPayload {
                    per_class: honest,
                    gaps: Vec::new(),
                })
                .unwrap_err();
            assert!(
                error.contains("cumulative per-class counters moved backward"),
                "{name}: {error}"
            );
        }

        // The refused reports committed nothing: the poisoned baseline stays
        // authoritative and equal-to-baseline reports are still accepted.
        state
            .record_report(&DeliveryReportPayload {
                per_class: poison(),
                gaps: Vec::new(),
            })
            .unwrap();
    }

    #[test]
    fn relay_stats_are_positive_stable_and_cumulative_per_connection() {
        let mut valid = DeliveryAccountability::default();
        valid.record_relay_stats(1_000, 4, 2, 1).unwrap();
        valid.record_relay_stats(1_000, 5, 2, 3).unwrap();
        valid.reset_room();
        valid.record_relay_stats(1_000, 5, 3, 3).unwrap();

        let invalid = [
            (
                "zero interval",
                None,
                [0, 0, 0, 0],
                "interval_ms must be positive",
            ),
            (
                "changed interval",
                Some([1_000, 4, 2, 1]),
                [2_000, 4, 2, 1],
                "interval_ms changed",
            ),
            (
                "sent moved backward",
                Some([1_000, 4, 2, 1]),
                [1_000, 3, 2, 1],
                "counters moved backward",
            ),
            (
                "dropped moved backward",
                Some([1_000, 4, 2, 1]),
                [1_000, 4, 1, 1],
                "counters moved backward",
            ),
            (
                "backpressure moved backward",
                Some([1_000, 4, 2, 1]),
                [1_000, 4, 2, 0],
                "counters moved backward",
            ),
        ];
        for (name, first, next, expected) in invalid {
            let mut state = DeliveryAccountability::default();
            if let Some([interval, sent, dropped, backpressure]) = first {
                state
                    .record_relay_stats(interval, sent, dropped, backpressure)
                    .unwrap();
            }
            let [interval, sent, dropped, backpressure] = next;
            let error = state
                .record_relay_stats(interval, sent, dropped, backpressure)
                .unwrap_err();
            assert!(error.contains(expected), "{name}: {error}");
        }

        let mut v2 = DeliveryAccountability::new(false);
        assert!(v2.record_relay_stats(1_000, 0, 0, 0).is_err());

        valid.reset_connection();
        valid.record_relay_stats(2_000, 0, 0, 0).unwrap();
    }

    #[test]
    fn reconnect_epoch_flood_hits_the_announcement_bound() {
        let sender = id(1);
        let mut state = DeliveryAccountability::default();
        state.rebaseline_snapshot(&[player(sender, 1)]).unwrap();

        // Exactly the bound's worth of newer announcements is accepted. The
        // literals pin the shipped threshold: retuning the constant must
        // consciously update this evidence.
        assert_eq!(MAX_ANNOUNCED_EPOCHS_PER_SENDER, 16);
        for epoch in 2..=17u32 {
            state.note_player_reconnected(sender, Some(epoch)).unwrap();
        }
        assert_eq!(
            state.announced_epochs.get(&sender).map(BTreeSet::len),
            Some(MAX_ANNOUNCED_EPOCHS_PER_SENDER)
        );

        // The next announcement is refused as server misbehavior and the
        // refused frame leaves the machine untouched.
        let error = state.note_player_reconnected(sender, Some(18)).unwrap_err();
        assert!(error.contains("unresolved announcement"), "{error}");
        assert_eq!(
            state.announced_epochs.get(&sender).map(BTreeSet::len),
            Some(MAX_ANNOUNCED_EPOCHS_PER_SENDER)
        );
    }

    #[test]
    fn uncoverable_departure_flood_stays_bounded() {
        let sender = id(3);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 1, 0)])
            .unwrap();

        // Each churn cycle announces a newer epoch and departs it with a
        // terminal watermark retirement can never cover (the issue #166
        // pathology), so both per-sender sets would grow monotonically.
        for epoch in 2..=17u32 {
            state.note_player_reconnected(sender, Some(epoch)).unwrap();
            state
                .note_player_left(sender, Some(epoch), Some(u64::MAX))
                .unwrap();
        }
        assert_eq!(
            state.announced_epochs.get(&sender).map(BTreeSet::len),
            Some(MAX_ANNOUNCED_EPOCHS_PER_SENDER)
        );
        assert_eq!(
            state.departed_count(sender),
            MAX_DEPARTED_SENDERS_PER_PLAYER
        );

        // The next cycle is refused at the announcement bound before either
        // structure can grow further.
        let error = state.note_player_reconnected(sender, Some(18)).unwrap_err();
        assert!(error.contains("unresolved announcement"), "{error}");
        assert_eq!(
            state.departed_count(sender),
            MAX_DEPARTED_SENDERS_PER_PLAYER
        );
    }

    #[test]
    fn healthy_reconnect_churn_never_accumulates_toward_the_bounds() {
        let sender = id(5);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 1, 0)])
            .unwrap();

        // Legitimate flapping retires instantly: an idle departure carries
        // final_seq == 0, so every churn cycle prunes both structures.
        for epoch in 2..=64u32 {
            state.note_player_reconnected(sender, Some(epoch)).unwrap();
            state
                .note_player_left(sender, Some(epoch), Some(0))
                .unwrap();
        }
        assert!(state.announced_epochs.is_empty());
        assert!(state.departed_senders.is_empty());
        assert!(state.senders.is_empty());
    }

    #[test]
    fn disjoint_gap_flood_hits_the_retention_ceiling() {
        let sender = id(4);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 1, 0)])
            .unwrap();

        // Four full reports of 256 singleton exact ranges saturate the bound;
        // counter deltas match the causal gap units exactly throughout.
        let batch_size = u64::try_from(DELIVERY_REPORT_MAX_GAPS).unwrap();
        for batch in 1..=4u64 {
            let gaps: Vec<DeliveryGap> = (0..DELIVERY_REPORT_MAX_GAPS as u64)
                .map(|index| {
                    let seq = (batch - 1) * batch_size + index + 1;
                    gap(sender, seq, seq)
                })
                .collect();
            let report = DeliveryReportPayload {
                gaps,
                per_class: counters_with_superseded(batch * batch_size),
            };
            state.record_report(&report).unwrap();
        }
        fn outstanding(state: &DeliveryAccountability) -> usize {
            state
                .pending_gaps
                .values()
                .map(Vec::len)
                .fold(0usize, usize::saturating_add)
        }
        assert_eq!(outstanding(&state), MAX_TOTAL_PENDING_GAPS);

        // One more exact range — even a single sequence — exceeds the ceiling,
        // and the refused report does not mutate pending state.
        let overflow = DeliveryReportPayload {
            gaps: vec![gap(sender, 4 * batch_size + 1, 4 * batch_size + 1)],
            per_class: counters_with_superseded(4 * batch_size + 1),
        };
        let error = state.record_report(&overflow).unwrap_err();
        assert!(error.contains("retention bound"), "{error}");
        assert_eq!(outstanding(&state), MAX_TOTAL_PENDING_GAPS);
    }

    #[test]
    fn a_report_at_the_retention_bound_passes_when_it_retires_a_departed_tail() {
        let departed = id(30);
        let live = id(31);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(departed, 1, 0), player_at(live, 1, 0)])
            .unwrap();
        state
            .note_player_left(departed, Some(1), Some(512))
            .unwrap();

        // The departed tail waits for its even sequences: 256 pending ranges.
        let mut units = 0u64;
        let odd: Vec<DeliveryGap> = (0..256u64)
            .map(|index| gap(departed, 2 * index + 1, 2 * index + 1))
            .collect();
        units += 256;
        state
            .record_report(&DeliveryReportPayload {
                gaps: odd,
                per_class: counters_with_superseded(units),
            })
            .unwrap();
        // A live sender fills the rest of the bound.
        for batch in 0..3u64 {
            let gaps: Vec<DeliveryGap> = (0..256u64)
                .map(|index| {
                    let seq = batch * 256 + index + 1;
                    gap(live, seq, seq)
                })
                .collect();
            units += 256;
            state
                .record_report(&DeliveryReportPayload {
                    gaps,
                    per_class: counters_with_superseded(units),
                })
                .unwrap();
        }
        let outstanding = |state: &DeliveryAccountability| {
            state
                .pending_gaps
                .values()
                .map(Vec::len)
                .fold(0usize, usize::saturating_add)
        };
        assert_eq!(outstanding(&state), MAX_TOTAL_PENDING_GAPS);

        // The even sequences complete the departed tail. The report adds 256
        // ranges, but the retirement then drops all 512 of that sender, so
        // 768 ranges are left: the report is within the bound.
        let even: Vec<DeliveryGap> = (1..=256u64)
            .map(|index| gap(departed, 2 * index, 2 * index))
            .collect();
        units += 256;
        state
            .record_report(&DeliveryReportPayload {
                gaps: even,
                per_class: counters_with_superseded(units),
            })
            .unwrap();
        assert_eq!(outstanding(&state), 768);
        assert!(state.departed_senders.is_empty());
        assert!(!state.senders.contains_key(&departed));
    }

    #[test]
    fn departure_bound_refuses_the_next_uncoverable_leave() {
        let sender = id(6);
        let mut state = DeliveryAccountability::default();
        state
            .rebaseline_snapshot(&[player_at(sender, 1, 0)])
            .unwrap();

        // One uncovered departure at the current epoch needs no announcement,
        // so the departure count runs one ahead of the announcements.
        state
            .note_player_left(sender, Some(1), Some(u64::MAX))
            .unwrap();
        for epoch in 2..=16u32 {
            state.note_player_reconnected(sender, Some(epoch)).unwrap();
            state
                .note_player_left(sender, Some(epoch), Some(u64::MAX))
                .unwrap();
        }
        assert_eq!(
            state.departed_count(sender),
            MAX_DEPARTED_SENDERS_PER_PLAYER
        );
        assert_eq!(
            state.announced_epochs.get(&sender).map(BTreeSet::len),
            Some(MAX_DEPARTED_SENDERS_PER_PLAYER - 1)
        );

        // The next announcement still fits under the announcement bound, but
        // its uncoverable leave is refused by the departure bound — proving
        // the two bounds are independent. The refused leave mutates nothing.
        state.note_player_reconnected(sender, Some(17)).unwrap();
        let error = state
            .note_player_left(sender, Some(17), Some(u64::MAX))
            .unwrap_err();
        assert!(error.contains("uncovered departure"), "{error}");
        assert_eq!(
            state.departed_count(sender),
            MAX_DEPARTED_SENDERS_PER_PLAYER
        );
        assert_eq!(
            state.announced_epochs.get(&sender).map(BTreeSet::len),
            Some(MAX_DEPARTED_SENDERS_PER_PLAYER)
        );
    }
}
