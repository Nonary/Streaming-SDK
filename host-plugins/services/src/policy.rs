use vibeshine_network_reporting::{Classification, ReasonCode};
use vibeshine_sdk::network::Purpose;

use crate::{AuditId, PluginNetworkFinding, PluginNetworkOperation, TargetKind};

pub const POLICY_VERSION: u32 = 7;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackStatus {
    /// The host has confirmed the candidate can meet the requirements.
    Available,
    Untested,
    Failed(String),
    Incompatible(String),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct FallbackCandidate {
    pub name: String,
    pub status: FallbackStatus,
}

/// Host inventory and results for the affected requirement, in preference order.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum FallbackAssessment {
    Incomplete(Vec<FallbackCandidate>),
    /// The host has enumerated every candidate. An empty list means there
    /// are no candidates. An untested candidate still prevents blocking.
    Complete(Vec<FallbackCandidate>),
}

impl FallbackAssessment {
    fn candidates(&self) -> &[FallbackCandidate] {
        let (Self::Incomplete(candidates) | Self::Complete(candidates)) = self;
        candidates
    }

    fn first_available(&self) -> Option<&str> {
        let routes = self.candidates();
        let mut names = std::collections::BTreeMap::new();
        for route in routes {
            *names.entry(route.name.as_str()).or_insert(0usize) += 1;
        }
        routes
            .iter()
            .find(|candidate| {
                candidate.status == FallbackStatus::Available
                    && evidence_line(&candidate.name)
                    && names[candidate.name.as_str()] == 1
            })
            .map(|candidate| candidate.name.as_str())
    }

    fn is_exhausted(&self) -> bool {
        let Self::Complete(candidates) = self else {
            return false;
        };
        let mut names = std::collections::BTreeSet::new();
        candidates.iter().all(|candidate| {
            evidence_line(&candidate.name)
                && names.insert(candidate.name.as_str())
                && match &candidate.status {
                    FallbackStatus::Failed(why) | FallbackStatus::Incompatible(why) => {
                        evidence_line(why)
                    }
                    FallbackStatus::Untested | FallbackStatus::Available => false,
                }
        })
    }
}

fn evidence_line(text: &str) -> bool {
    !text.trim().is_empty()
        && !text
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}

/// Evidence from a trusted service adapter for the given reason and target.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum HostEvidence {
    Observation,
    VerifiedSecurityViolation,
    Fallbacks(FallbackAssessment),
    /// A launch has a finite preparation window. A provider observation
    /// describes what was pending but cannot authorize the timeout.
    PreparationDeadline {
        deadline: std::time::Instant,
        pending: Option<(ReasonCode, AuditId)>,
    },
    PluginNetwork {
        operation: PluginNetworkOperation,
        purpose: Purpose,
        finding: PluginNetworkFinding,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Evidence {
    ComponentReport,
    Host(HostEvidence),
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Decision {
    Continue,
    /// The adapter may try the candidate and assess the outcome in a later report.
    UseFallback {
        candidate: String,
    },
    /// Evidence is inconclusive. The adapter should resolve it before admission.
    NeedsEvidence,
    Reject,
    Terminate,
    AlreadyEnforced,
}

pub(super) enum PolicyOutcome {
    Advisory(Classification, Decision),
    Block(Classification),
}

pub(super) fn evaluate(
    reason: ReasonCode,
    evidence: &Evidence,
    target: TargetKind,
) -> PolicyOutcome {
    use Classification::{Critical, Informational, SecurityPolicy, Warning};
    use PolicyOutcome::{Advisory, Block};

    if reason == ReasonCode::PluginCleanupFailed {
        return Advisory(Warning, Decision::Continue);
    }
    if target != TargetKind::Request
        && matches!(
            reason,
            ReasonCode::HttpInvalidRequest | ReasonCode::StreamPrerequisiteUnavailable
        )
    {
        return Advisory(Warning, Decision::NeedsEvidence);
    }
    if reason == ReasonCode::StreamPreparationDeadlineExceeded {
        return match evidence {
            Evidence::Host(HostEvidence::PreparationDeadline { deadline, .. })
                if target == TargetKind::Request && std::time::Instant::now() >= *deadline =>
            {
                Block(Critical)
            }
            _ => Advisory(Warning, Decision::NeedsEvidence),
        };
    }
    let assessment = match evidence {
        Evidence::Host(HostEvidence::Fallbacks(assessment)) => Some(assessment),
        _ => None,
    };
    let fallback = || {
        assessment
            .and_then(FallbackAssessment::first_available)
            .map(|candidate| Decision::UseFallback {
                candidate: candidate.to_owned(),
            })
    };

    match reason.classification() {
        SecurityPolicy if verified_security_violation(reason, evidence) => Block(SecurityPolicy),
        SecurityPolicy => Advisory(Warning, Decision::NeedsEvidence),
        Critical if assessment.is_some_and(FallbackAssessment::is_exhausted) => Block(Critical),
        Critical => Advisory(Warning, fallback().unwrap_or(Decision::NeedsEvidence)),
        Warning => Advisory(Warning, fallback().unwrap_or(Decision::Continue)),
        Informational => Advisory(Informational, Decision::Continue),
    }
}

fn verified_security_violation(reason: ReasonCode, evidence: &Evidence) -> bool {
    match evidence {
        Evidence::Host(HostEvidence::VerifiedSecurityViolation) => true,
        Evidence::Host(HostEvidence::PluginNetwork { finding, .. }) => finding.reason() == reason,
        _ => false,
    }
}
