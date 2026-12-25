//! Action and vote windows: per-player slots, stakes proposals, votes,
//! and early-close rules. Pure domain: no clocks, no I/O.

use std::collections::BTreeMap;

use serde::{Deserialize, Serialize};

use crate::dice::{DiceExpression, RollResult};
use crate::model::{CampaignId, UserId};

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(transparent)]
pub struct WindowId(pub String);

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowKind {
    Action,
    Vote,
}

#[derive(
    Debug, Clone, Copy, Default, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize,
)]
#[serde(rename_all = "snake_case")]
pub enum WindowPreset {
    LiveEvening15m,
    Fast2h,
    #[default]
    Standard12h,
    Relaxed24h,
}

impl WindowPreset {
    #[must_use]
    pub const fn duration_secs(&self) -> u64 {
        match self {
            Self::LiveEvening15m => 15 * 60,
            Self::Fast2h => 2 * 60 * 60,
            Self::Standard12h => 12 * 60 * 60,
            Self::Relaxed24h => 24 * 60 * 60,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WindowStatus {
    Open,
    Closing,
    Closed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RollOutcome {
    CriticalSuccess,
    FullSuccess,
    PartialSuccess,
    Failure,
}

impl RollOutcome {
    #[must_use]
    pub const fn is_success(self) -> bool {
        !matches!(self, Self::Failure)
    }

    #[must_use]
    pub const fn label_ru(self) -> &'static str {
        match self {
            Self::CriticalSuccess => "Критический успех",
            Self::FullSuccess => "Успех",
            Self::PartialSuccess => "Успех с ценой",
            Self::Failure => "Провал",
        }
    }
}

/// Classify a d20 roll against `dc` into 4 transparent outcomes.
/// - `CriticalSuccess`: natural 20 or `total >= dc + 5`
/// - `FullSuccess`: `dc <= total < dc + 5` (and not natural 1)
/// - `PartialSuccess`: `dc - 2 <= total < dc` (and not natural 1)
/// - Failure: natural 1 or `total <= dc - 3`
#[must_use]
pub fn classify_roll_outcome(roll: &RollResult, dc: u8) -> RollOutcome {
    let target = i64::from(dc);
    let nat_d20 = roll.natural_d20();
    if nat_d20 == Some(20) {
        return RollOutcome::CriticalSuccess;
    }
    if nat_d20 == Some(1) {
        return RollOutcome::Failure;
    }
    if roll.total >= target + 5 {
        RollOutcome::CriticalSuccess
    } else if roll.total >= target {
        RollOutcome::FullSuccess
    } else if roll.total >= target - 2 {
        RollOutcome::PartialSuccess
    } else {
        RollOutcome::Failure
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StakesChoice {
    #[default]
    RiskyRoll,
    SafeFallback,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StakesProposal {
    pub understood_intent: String,
    pub check_label: Option<String>,
    pub formula: Option<DiceExpression>,
    pub difficulty_label: Option<String>,
    pub dc: Option<u8>,
    pub failure_cost: String,
    pub safe_fallback: String,
    pub message_id: Option<i64>,
    #[serde(default)]
    pub leverage_label: Option<String>,
    #[serde(default)]
    pub leverage_hook_id: Option<String>,
    #[serde(default)]
    pub is_save: bool,
    #[serde(default)]
    pub formula_breakdown: Option<String>,
    #[serde(default)]
    pub chosen_branch: StakesChoice,
}

impl StakesProposal {
    /// Single source of truth for whether this stakes card requires a dice roll.
    #[must_use]
    pub const fn requires_roll(&self) -> bool {
        self.formula.is_some() && self.dc.is_some()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TieBreaker {
    CaptainThenRandom,
    Random,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PlayerSlotState {
    Pending,
    ActionRecorded {
        text: String,
        source_message_id: i64,
        stakes: Option<Box<StakesProposal>>,
        confirmed: bool,
        locked_roll: Option<RollResult>,
        ready: bool,
        #[serde(default)]
        action_rev: u32,
        #[serde(default)]
        stakes_message_id: Option<i64>,
    },
    Paused {
        missed_streak: u8,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteOption {
    pub id: String,
    pub label: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct VoteWindowState {
    pub prompt: String,
    pub options: Vec<VoteOption>,
    pub votes: BTreeMap<UserId, String>,
    pub tie_breaker: TieBreaker,
    pub extended_once: bool,
    #[serde(default)]
    pub resolved_winner: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ActionWindow {
    pub id: WindowId,
    pub campaign_id: CampaignId,
    pub scene_id: String,
    pub kind: WindowKind,
    pub status: WindowStatus,
    pub opens_at_ms: u64,
    pub deadline_ms: u64,
    pub version: i64,
    pub scoreboard_message_id: Option<i64>,
    pub slots: BTreeMap<UserId, PlayerSlotState>,
    pub vote: Option<VoteWindowState>,
    #[serde(default)]
    pub closing_started_at_ms: Option<u64>,
    #[serde(default)]
    pub resolve_attempts: u8,
    #[serde(default)]
    pub next_retry_at_ms: Option<u64>,
    #[serde(default)]
    pub reminded_before_deadline: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WindowError {
    #[error("window is not open")]
    WindowNotOpen,
    #[error("operation not allowed for this window kind")]
    WrongWindowKind,
    #[error("slot for user {0} not found")]
    SlotMissing(UserId),
    #[error("player is paused")]
    PlayerPaused,
    #[error("no recorded action for this player")]
    NoActionRecorded,
    #[error("roll already locked for this action")]
    RollAlreadyLocked,
    #[error("stakes require a dice roll before marking ready")]
    RollRequired,
    #[error("window has no vote state")]
    NoVoteWindow,
    #[error("unknown vote option {0:?}")]
    UnknownVoteOption(String),
}

impl ActionWindow {
    #[must_use]
    pub fn active_players(&self) -> Vec<UserId> {
        self.slots
            .iter()
            .filter(|(_, state)| !matches!(state, PlayerSlotState::Paused { .. }))
            .map(|(user, _)| *user)
            .collect()
    }

    #[must_use]
    pub fn all_active_ready(&self) -> bool {
        let active = self.active_players();
        !active.is_empty()
            && active.iter().all(|user| {
                matches!(
                    self.slots.get(user),
                    Some(PlayerSlotState::ActionRecorded { ready: true, .. })
                )
            })
    }

    #[must_use]
    pub fn all_active_voted(&self) -> bool {
        let Some(vote) = &self.vote else {
            return false;
        };
        let active = self.active_players();
        !active.is_empty() && active.iter().all(|user| vote.votes.contains_key(user))
    }

    #[must_use]
    pub fn can_close_early(&self) -> bool {
        self.status == WindowStatus::Open
            && match self.kind {
                WindowKind::Action => self.all_active_ready(),
                WindowKind::Vote => self.all_active_voted(),
            }
    }

    /// Validate before invoking the stakes router LLM that `user` may record or
    /// revise an action in this window.
    pub fn can_accept_action(&self, user: UserId) -> Result<(), WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        if self.kind != WindowKind::Action {
            return Err(WindowError::WrongWindowKind);
        }
        match self.slots.get(&user) {
            None => Err(WindowError::SlotMissing(user)),
            Some(PlayerSlotState::Paused { .. }) => Err(WindowError::PlayerPaused),
            Some(
                PlayerSlotState::ActionRecorded {
                    locked_roll: Some(_),
                    ..
                }
                | PlayerSlotState::ActionRecorded { ready: true, .. },
            ) => Err(WindowError::RollAlreadyLocked),
            Some(PlayerSlotState::Pending | PlayerSlotState::ActionRecorded { .. }) => Ok(()),
        }
    }

    #[must_use]
    pub fn slot_action_rev(&self, user: UserId) -> Option<u32> {
        match self.slots.get(&user) {
            Some(PlayerSlotState::ActionRecorded { action_rev, .. }) => Some(*action_rev),
            _ => None,
        }
    }

    #[must_use]
    pub fn slot_stakes_message_id(&self, user: UserId) -> Option<i64> {
        match self.slots.get(&user) {
            Some(PlayerSlotState::ActionRecorded {
                stakes_message_id,
                stakes,
                ..
            }) => (*stakes_message_id).or_else(|| stakes.as_deref().and_then(|s| s.message_id)),
            _ => None,
        }
    }

    pub fn set_stakes_message_id(&mut self, user: UserId, message_id: i64) {
        if let Some(PlayerSlotState::ActionRecorded {
            stakes_message_id,
            stakes,
            ..
        }) = self.slots.get_mut(&user)
        {
            *stakes_message_id = Some(message_id);
            if let Some(st) = stakes.as_deref_mut() {
                st.message_id = Some(message_id);
            }
        }
    }

    pub fn record_action(
        &mut self,
        user: UserId,
        text: String,
        source_message_id: i64,
        stakes: Option<StakesProposal>,
    ) -> Result<(), WindowError> {
        self.can_accept_action(user)?;
        let (prev_rev, prev_stakes_msg) = match self.slots.get(&user) {
            Some(PlayerSlotState::ActionRecorded {
                action_rev,
                stakes_message_id,
                ..
            }) => (*action_rev, *stakes_message_id),
            _ => (0, None),
        };
        let stakes_msg = stakes
            .as_ref()
            .and_then(|s| s.message_id)
            .or(prev_stakes_msg);
        self.slots.insert(
            user,
            PlayerSlotState::ActionRecorded {
                text,
                source_message_id,
                stakes: stakes.map(Box::new),
                confirmed: false,
                locked_roll: None,
                ready: false,
                action_rev: prev_rev.saturating_add(1),
                stakes_message_id: stakes_msg,
            },
        );
        Ok(())
    }

    pub fn choose_safe_fallback(&mut self, user: UserId) -> Result<String, WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        if self.kind != WindowKind::Action {
            return Err(WindowError::WrongWindowKind);
        }
        match self.slots.get_mut(&user) {
            Some(PlayerSlotState::ActionRecorded {
                stakes,
                confirmed,
                locked_roll,
                ready,
                ..
            }) => {
                if locked_roll.is_some() || *ready {
                    return Err(WindowError::RollAlreadyLocked);
                }
                let fallback_text = stakes
                    .as_deref()
                    .map(|s| s.safe_fallback.trim().to_owned())
                    .filter(|s| !s.is_empty())
                    .ok_or(WindowError::NoActionRecorded)?;
                if let Some(st) = stakes.as_deref_mut() {
                    st.dc = None;
                    st.formula = None;
                    st.leverage_label = None;
                    st.leverage_hook_id = None;
                    st.chosen_branch = StakesChoice::SafeFallback;
                }
                *confirmed = true;
                *locked_roll = None;
                *ready = true;
                Ok(fallback_text)
            }
            Some(PlayerSlotState::Paused { .. }) => Err(WindowError::PlayerPaused),
            Some(PlayerSlotState::Pending) => Err(WindowError::NoActionRecorded),
            None => Err(WindowError::SlotMissing(user)),
        }
    }

    pub fn confirm_and_lock_roll(
        &mut self,
        user: UserId,
        roll: RollResult,
    ) -> Result<(), WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        if self.kind != WindowKind::Action {
            return Err(WindowError::WrongWindowKind);
        }
        match self.slots.get_mut(&user) {
            Some(PlayerSlotState::ActionRecorded {
                confirmed,
                locked_roll,
                ready,
                ..
            }) => {
                if locked_roll.is_some() || *ready {
                    return Err(WindowError::RollAlreadyLocked);
                }
                *confirmed = true;
                *locked_roll = Some(roll);
                *ready = true;
                Ok(())
            }
            Some(PlayerSlotState::Paused { .. }) => Err(WindowError::PlayerPaused),
            Some(PlayerSlotState::Pending) => Err(WindowError::NoActionRecorded),
            None => Err(WindowError::SlotMissing(user)),
        }
    }

    pub fn mark_ready(&mut self, user: UserId) -> Result<(), WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        if self.kind != WindowKind::Action {
            return Err(WindowError::WrongWindowKind);
        }
        match self.slots.get_mut(&user) {
            Some(PlayerSlotState::ActionRecorded {
                stakes,
                confirmed,
                locked_roll,
                ready,
                ..
            }) => {
                if locked_roll.is_some() || *ready {
                    return Err(WindowError::RollAlreadyLocked);
                }
                if stakes.as_deref().is_some_and(StakesProposal::requires_roll) {
                    return Err(WindowError::RollRequired);
                }
                *confirmed = true;
                *ready = true;
                Ok(())
            }
            Some(PlayerSlotState::Paused { .. }) => Err(WindowError::PlayerPaused),
            Some(PlayerSlotState::Pending) => Err(WindowError::NoActionRecorded),
            None => Err(WindowError::SlotMissing(user)),
        }
    }

    pub fn pause_player(&mut self, user: UserId, missed_streak: u8) -> Result<(), WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        match self.slots.get(&user) {
            None => return Err(WindowError::SlotMissing(user)),
            Some(
                PlayerSlotState::ActionRecorded {
                    locked_roll: Some(_),
                    ..
                }
                | PlayerSlotState::ActionRecorded { ready: true, .. },
            ) => {
                return Err(WindowError::RollAlreadyLocked);
            }
            Some(_) => {}
        }
        self.slots
            .insert(user, PlayerSlotState::Paused { missed_streak });
        if let Some(vote) = self.vote.as_mut() {
            vote.votes.remove(&user);
        }
        Ok(())
    }

    pub fn cast_vote(&mut self, user: UserId, option_id: &str) -> Result<(), WindowError> {
        if self.status != WindowStatus::Open {
            return Err(WindowError::WindowNotOpen);
        }
        if self.kind != WindowKind::Vote {
            return Err(WindowError::WrongWindowKind);
        }
        match self.slots.get(&user) {
            None => return Err(WindowError::SlotMissing(user)),
            Some(PlayerSlotState::Paused { .. }) => return Err(WindowError::PlayerPaused),
            Some(_) => {}
        }
        let Some(vote) = self.vote.as_mut() else {
            return Err(WindowError::NoVoteWindow);
        };
        if !vote.options.iter().any(|option| option.id == option_id) {
            return Err(WindowError::UnknownVoteOption(option_id.to_string()));
        }
        vote.votes.insert(user, option_id.to_string());
        Ok(())
    }

    /// Resolve a vote window among active voters. Silence never counts as a vote.
    /// Returns `None` if nobody voted.
    #[must_use]
    pub fn resolve_vote(&self, captain: UserId) -> Option<String> {
        let vote = self.vote.as_ref()?;
        if let Some(winner) = vote.resolved_winner.as_ref() {
            return Some(winner.clone());
        }
        let active: std::collections::BTreeSet<UserId> =
            self.active_players().into_iter().collect();
        let mut counts: BTreeMap<&str, usize> = BTreeMap::new();
        for (voter, choice) in &vote.votes {
            if active.contains(voter) {
                *counts.entry(choice.as_str()).or_insert(0) += 1;
            }
        }
        let max_votes = counts.values().copied().max()?;
        let tied: Vec<&str> = counts
            .into_iter()
            .filter_map(|(opt, count)| (count == max_votes).then_some(opt))
            .collect();
        if tied.len() == 1 {
            return Some(tied[0].to_string());
        }
        if vote.tie_breaker == TieBreaker::CaptainThenRandom
            && let Some(captain_choice) = vote.votes.get(&captain)
            && tied.contains(&captain_choice.as_str())
        {
            return Some(captain_choice.clone());
        }
        // Deterministic tie-breaker keyed on campaign + window ID so retries and previews agree.
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        for b in self
            .campaign_id
            .0
            .as_bytes()
            .iter()
            .chain(b":")
            .chain(self.id.0.as_bytes())
        {
            hash ^= u64::from(*b);
            hash = hash.wrapping_mul(0x0100_0000_01b3);
        }
        let idx = usize::try_from(hash % (tied.len() as u64)).unwrap_or(0);
        Some(tied[idx].to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn vote_state() -> VoteWindowState {
        VoteWindowState {
            prompt: "Куда идем?".into(),
            options: vec![
                VoteOption {
                    id: "crypt".into(),
                    label: "Склеп".into(),
                    hint: None,
                },
                VoteOption {
                    id: "tavern".into(),
                    label: "Таверна".into(),
                    hint: None,
                },
            ],
            votes: BTreeMap::new(),
            tie_breaker: TieBreaker::CaptainThenRandom,
            extended_once: false,
            resolved_winner: None,
        }
    }

    fn window_with(kind: WindowKind, players: &[i64]) -> ActionWindow {
        let vote = (kind == WindowKind::Vote).then(vote_state);
        ActionWindow {
            id: WindowId("win-1".into()),
            campaign_id: CampaignId("camp-1".into()),
            scene_id: "scene-1".into(),
            kind,
            status: WindowStatus::Open,
            opens_at_ms: 0,
            deadline_ms: 900_000,
            version: 1,
            scoreboard_message_id: None,
            slots: players
                .iter()
                .map(|id| (UserId(*id), PlayerSlotState::Pending))
                .collect(),
            vote,
            closing_started_at_ms: None,
            resolve_attempts: 0,
            next_retry_at_ms: None,
            reminded_before_deadline: false,
        }
    }

    fn locked_roll(total: i64) -> RollResult {
        RollResult {
            terms: Vec::new(),
            total,
        }
    }

    #[test]
    fn action_window_closes_early_when_everyone_is_ready() {
        let mut window = window_with(WindowKind::Action, &[1, 2]);
        assert!(!window.can_close_early());

        for user in [UserId(1), UserId(2)] {
            window
                .record_action(user, "осматриваю зал".into(), 10, None)
                .unwrap();
            window.confirm_and_lock_roll(user, locked_roll(14)).unwrap();
        }
        assert!(window.can_close_early());
        assert!(matches!(
            window.record_action(UserId(1), "передумал".into(), 11, None),
            Err(WindowError::RollAlreadyLocked)
        ));
    }

    #[test]
    fn paused_players_are_excluded_and_silence_is_not_a_vote() {
        let mut window = window_with(WindowKind::Vote, &[1, 2, 3]);
        window.cast_vote(UserId(1), "crypt").unwrap();
        window.cast_vote(UserId(2), "tavern").unwrap();
        assert!(!window.can_close_early());

        window.pause_player(UserId(3), 2).unwrap();
        assert!(window.can_close_early());
        assert_eq!(window.resolve_vote(UserId(1)), Some("crypt".to_string()));
        assert!(matches!(
            window.cast_vote(UserId(3), "crypt"),
            Err(WindowError::PlayerPaused)
        ));
    }

    #[test]
    fn committed_safe_fallback_and_unrolled_stakes_enforce_guards() {
        let mut window = window_with(WindowKind::Action, &[1]);
        let stakes = StakesProposal {
            understood_intent: "взлом".into(),
            check_label: Some("Ловкость рук".into()),
            formula: Some(DiceExpression::parse("1d20+3").unwrap()),
            difficulty_label: Some("Средне".into()),
            dc: Some(13),
            failure_cost: "шум".into(),
            safe_fallback: "обойти тихо".into(),
            message_id: None,
            leverage_label: None,
            leverage_hook_id: None,
            is_save: false,
            formula_breakdown: None,
            chosen_branch: StakesChoice::RiskyRoll,
        };
        assert!(stakes.requires_roll());
        window
            .record_action(UserId(1), "взламываю".into(), 10, Some(stakes))
            .unwrap();
        assert_eq!(window.slot_action_rev(UserId(1)), Some(1));
        assert!(matches!(
            window.mark_ready(UserId(1)),
            Err(WindowError::RollRequired)
        ));
        assert_eq!(
            window.choose_safe_fallback(UserId(1)).unwrap(),
            "обойти тихо"
        );
        // SafeFallback commits `ready: true`: subsequent record_action or pause must be rejected.
        assert!(matches!(
            window.record_action(UserId(1), "передумал".into(), 11, None),
            Err(WindowError::RollAlreadyLocked)
        ));
        assert!(matches!(
            window.pause_player(UserId(1), 1),
            Err(WindowError::RollAlreadyLocked)
        ));
        // Non-members cannot inject slots via record_action or cast_vote.
        assert!(matches!(
            window.record_action(UserId(999), "чужак".into(), 12, None),
            Err(WindowError::SlotMissing(UserId(999)))
        ));
    }
}
