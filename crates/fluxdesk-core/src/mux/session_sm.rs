use std::time::{Duration, Instant};

use fluxdesk_proto::MediaCapabilities;

use crate::transport::RouteKind;

pub const DEFAULT_RECONNECT_GRACE: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RouteCandidate {
    pub route: RouteKind,
    pub addr: String,
    pub priority: u8,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CloseReason {
    UserRequested,
    PeerClosed,
    AuthFailed(String),
    RejectedPreemptionDisabled,
    ReconnectGraceExpired,
    TransportError(String),
}

/// Unified session state machine covering route probing, Ed25519 mTLS auth,
/// capability negotiation, active streaming with epoch tracking, 8s reconnect grace,
/// and single-active-controller preemption.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum SessionState {
    Idle,
    ProbingRoutes {
        candidates: Vec<RouteCandidate>,
    },
    Connecting {
        active_route: RouteKind,
        attempt: u8,
    },
    Authenticating {
        peer_ed25519: [u8; 32],
    },
    Negotiating {
        offer: MediaCapabilities,
    },
    Streaming {
        session_id: u64,
        active_route: RouteKind,
        stream_epoch: u32,
        epoch_started_at: Instant,
    },
    Reconnecting {
        session_id: u64,
        last_frame_id: u32,
        last_stream_epoch: u32,
        grace_deadline: Instant,
    },
    Preempted {
        by_device_name: String,
    },
    Closed {
        reason: CloseReason,
    },
}

impl SessionState {
    pub fn stream_epoch(&self) -> Option<u32> {
        match self {
            Self::Streaming { stream_epoch, .. } => Some(*stream_epoch),
            _ => None,
        }
    }

    pub fn is_active(&self) -> bool {
        matches!(self, Self::Streaming { .. } | Self::Reconnecting { .. })
    }
}

/// Host-side coordinator enforcing Single Active Controller and 8s reconnection grace.
#[derive(Debug)]
pub struct HostSessionCoordinator {
    state: SessionState,
    active_controller_id: Option<String>,
    next_session_id: u64,
}

impl Default for HostSessionCoordinator {
    fn default() -> Self {
        Self::new()
    }
}

impl HostSessionCoordinator {
    pub fn new() -> Self {
        Self {
            state: SessionState::Idle,
            active_controller_id: None,
            next_session_id: 1,
        }
    }

    pub fn state(&self) -> &SessionState {
        &self.state
    }

    /// Admit a new controller. If a controller is already active, either preempts it
    /// (when `take_over_if_busy` is true) or rejects the incoming request.
    pub fn admit_controller(
        &mut self,
        controller_device_id: &str,
        controller_name: &str,
        route: RouteKind,
        take_over_if_busy: bool,
        now: Instant,
    ) -> Result<(u64, Option<String>), CloseReason> {
        let mut preempted_old = None;
        if let Some(existing) = &self.active_controller_id {
            if existing != controller_device_id {
                if !take_over_if_busy {
                    return Err(CloseReason::RejectedPreemptionDisabled);
                }
                preempted_old = Some(controller_name.to_string());
            }
        }

        let sid = self.next_session_id;
        self.next_session_id = self.next_session_id.wrapping_add(1);
        self.active_controller_id = Some(controller_device_id.to_string());
        self.state = SessionState::Streaming {
            session_id: sid,
            active_route: route,
            stream_epoch: 1,
            epoch_started_at: now,
        };
        Ok((sid, preempted_old))
    }

    pub fn bump_epoch(&mut self, now: Instant) -> Option<u32> {
        if let SessionState::Streaming {
            stream_epoch,
            epoch_started_at,
            ..
        } = &mut self.state
        {
            *stream_epoch = stream_epoch.wrapping_add(1);
            *epoch_started_at = now;
            return Some(*stream_epoch);
        }
        None
    }

    pub fn enter_reconnecting(&mut self, last_frame_id: u32, now: Instant) -> bool {
        if let SessionState::Streaming {
            session_id,
            stream_epoch,
            ..
        } = self.state
        {
            self.state = SessionState::Reconnecting {
                session_id,
                last_frame_id,
                last_stream_epoch: stream_epoch,
                grace_deadline: now + DEFAULT_RECONNECT_GRACE,
            };
            true
        } else {
            false
        }
    }

    /// Transition to `Reconnecting` only if the currently tracked session matches `expected_session_id`.
    /// Prevents a superseded pipeline's delayed teardown from clobbering a newly admitted session.
    pub fn enter_reconnecting_for(
        &mut self,
        expected_session_id: u64,
        last_frame_id: u32,
        now: Instant,
    ) -> bool {
        match self.state {
            SessionState::Streaming { session_id, .. } if session_id == expected_session_id => {
                self.enter_reconnecting(last_frame_id, now)
            }
            _ => false,
        }
    }

    pub fn resume_if_within_grace(
        &mut self,
        session_id: u64,
        route: RouteKind,
        now: Instant,
    ) -> Option<u32> {
        if let SessionState::Reconnecting {
            session_id: expected_sid,
            last_stream_epoch,
            grace_deadline,
            ..
        } = self.state
        {
            if session_id == expected_sid && now <= grace_deadline {
                let next_epoch = last_stream_epoch.wrapping_add(1).max(1);
                self.state = SessionState::Streaming {
                    session_id,
                    active_route: route,
                    stream_epoch: next_epoch,
                    epoch_started_at: now,
                };
                return Some(next_epoch);
            }
        }
        None
    }

    /// Resume a reconnecting controller by `controller_id` within the 8s grace window.
    pub fn resume_controller_if_within_grace(
        &mut self,
        controller_id: &str,
        route: RouteKind,
        now: Instant,
    ) -> Option<(u64, u32)> {
        if self.active_controller_id.as_deref() != Some(controller_id) {
            return None;
        }
        if let SessionState::Reconnecting {
            session_id,
            last_stream_epoch,
            grace_deadline,
            ..
        } = self.state
        {
            if now <= grace_deadline {
                let next_epoch = last_stream_epoch.wrapping_add(1).max(1);
                self.state = SessionState::Streaming {
                    session_id,
                    active_route: route,
                    stream_epoch: next_epoch,
                    epoch_started_at: now,
                };
                return Some((session_id, next_epoch));
            }
        }
        None
    }

    pub fn tick_grace_expiry(&mut self, now: Instant) -> bool {
        if let SessionState::Reconnecting { grace_deadline, .. } = self.state {
            if now > grace_deadline {
                self.state = SessionState::Closed {
                    reason: CloseReason::ReconnectGraceExpired,
                };
                self.active_controller_id = None;
                return true;
            }
        }
        false
    }

    pub fn close(&mut self, reason: CloseReason) {
        self.state = SessionState::Closed { reason };
        self.active_controller_id = None;
    }

    /// Close only if the currently active session matches `expected_session_id`.
    pub fn close_for(&mut self, expected_session_id: u64, reason: CloseReason) -> bool {
        match self.state {
            SessionState::Streaming { session_id, .. }
            | SessionState::Reconnecting { session_id, .. }
                if session_id == expected_session_id =>
            {
                self.close(reason);
                true
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn preemption_and_grace_window_behave_per_spec() {
        let t0 = Instant::now();
        let mut sm = HostSessionCoordinator::new();
        let (sid1, preempted) = sm
            .admit_controller("ctrl-a", "A", RouteKind::LanDirect, true, t0)
            .unwrap();
        assert!(preempted.is_none());
        assert_eq!(sm.state().stream_epoch(), Some(1));

        // B rejected when take_over_if_busy is false
        let err = sm
            .admit_controller("ctrl-b", "B", RouteKind::EasyTierP2p, false, t0)
            .unwrap_err();
        assert_eq!(err, CloseReason::RejectedPreemptionDisabled);

        // B allowed when take_over_if_busy is true
        let (sid2, preempted) = sm
            .admit_controller("ctrl-b", "B", RouteKind::EasyTierP2p, true, t0)
            .unwrap();
        assert_ne!(sid1, sid2);
        assert_eq!(preempted.as_deref(), Some("B"));

        // Enter reconnecting and resume within 8s grace
        assert!(sm.enter_reconnecting(99, t0 + Duration::from_secs(1)));
        assert!(!sm.tick_grace_expiry(t0 + Duration::from_secs(5)));
        let bumped = sm
            .resume_if_within_grace(sid2, RouteKind::LanDirect, t0 + Duration::from_secs(6))
            .expect("resume within 8s grace");
        assert_eq!(bumped, 2);
        assert_eq!(sm.bump_epoch(t0 + Duration::from_secs(7)), Some(3));

        // Expiry past 8s closes session
        assert!(sm.enter_reconnecting(120, t0 + Duration::from_secs(10)));
        assert!(sm.tick_grace_expiry(t0 + Duration::from_secs(19)));
        assert!(matches!(
            sm.state(),
            SessionState::Closed {
                reason: CloseReason::ReconnectGraceExpired
            }
        ));
    }

    #[test]
    fn superseded_pipeline_exit_cannot_clobber_reconnected_session() {
        let t0 = Instant::now();
        let mut sm = HostSessionCoordinator::new();
        let (sid1, _) = sm
            .admit_controller("ctrl-a", "A", RouteKind::LanDirect, true, t0)
            .unwrap();
        let (sid2, _) = sm
            .admit_controller("ctrl-a", "A", RouteKind::LanDirect, true, t0 + Duration::from_millis(50))
            .unwrap();
        assert_ne!(sid1, sid2);

        // Old pipeline sid1 exits late (either unclean or clean): must not touch sid2.
        assert!(!sm.enter_reconnecting_for(sid1, 0, t0 + Duration::from_millis(100)));
        assert!(!sm.close_for(sid1, CloseReason::UserRequested));
        assert!(matches!(
            sm.state(),
            SessionState::Streaming { session_id, .. } if *session_id == sid2
        ));

        // Current sid2 exit transitions cleanly.
        assert!(sm.close_for(sid2, CloseReason::UserRequested));
        assert!(matches!(
            sm.state(),
            SessionState::Closed {
                reason: CloseReason::UserRequested
            }
        ));
    }
}
