use std::panic::{AssertUnwindSafe, Location, catch_unwind};
use std::sync::Arc;
use std::sync::atomic::AtomicU64;
use std::time::SystemTime;

use vibeshine_network_reporting::Condition;

use super::Target;
use super::executor::ExecutorKey;
use crate::audit::{AuditEvent, AuditRecorder, EmergencyLogger, RecordError, StderrEmergencyLog};
use crate::policy::{self, Decision, Evidence, HostEvidence, PolicyOutcome};
use crate::{AuditId, DecisionReceipt, Enforcement, Origin, TargetId, TargetKind, next_serial};

pub(super) struct AuthorizedRejection(Enforcement);
pub(super) struct AuthorizedTermination(Enforcement);

impl AuthorizedRejection {
    pub(super) fn consume(self, _: ExecutorKey) -> Enforcement {
        self.0
    }
}

impl AuthorizedTermination {
    pub(super) fn consume(self, _: ExecutorKey) -> Enforcement {
        self.0
    }
}

pub(crate) struct DecisionAuthority {
    recorder: Arc<dyn AuditRecorder>,
    emergency: Arc<dyn EmergencyLogger>,
}

impl DecisionAuthority {
    pub(crate) fn new(
        recorder: Arc<dyn AuditRecorder>,
        emergency: Arc<dyn EmergencyLogger>,
    ) -> Self {
        Self {
            recorder,
            emergency,
        }
    }

    pub(crate) fn report(
        &self,
        target: TargetId,
        origin: Origin,
        condition: Condition,
        location: &'static Location<'static>,
    ) -> DecisionReceipt {
        let event = self.evaluate_and_record(
            target,
            origin,
            condition,
            Evidence::ComponentReport,
            location,
            false,
        );
        DecisionReceipt {
            audit_id: event.id,
            decision: event.decision,
        }
    }

    pub(crate) fn assess(
        &self,
        target: &mut Target,
        origin: Origin,
        condition: Condition,
        evidence: HostEvidence,
        location: &'static Location<'static>,
    ) -> (DecisionReceipt, Option<super::executor::Dispatch>) {
        let event = self.evaluate_and_record(
            target.id(),
            origin,
            condition,
            Evidence::Host(evidence),
            location,
            target.0.can_enforce(),
        );
        let enforcement = Enforcement {
            target: event.target,
            reason: event.condition.reason,
            audit_id: event.id,
        };
        let dispatch = match event.decision {
            Decision::Reject => Some(
                target
                    .0
                    .reject(AuthorizedRejection(enforcement))
                    .expect("the authority authorized this open request"),
            ),
            Decision::Terminate => Some(
                target
                    .0
                    .terminate(AuthorizedTermination(enforcement))
                    .expect("the authority authorized this open session"),
            ),
            _ => None,
        };
        (
            DecisionReceipt {
                audit_id: event.id,
                decision: event.decision,
            },
            dispatch,
        )
    }

    fn evaluate_and_record(
        &self,
        target: TargetId,
        origin: Origin,
        condition: Condition,
        evidence: Evidence,
        location: &'static Location<'static>,
        can_enforce: bool,
    ) -> AuditEvent {
        static NEXT_AUDIT: AtomicU64 = AtomicU64::new(1);

        let (classification, decision) =
            match policy::evaluate(condition.reason, &evidence, target.kind()) {
                PolicyOutcome::Advisory(classification, decision) => (classification, decision),
                PolicyOutcome::Block(classification) if !can_enforce => {
                    (classification, Decision::AlreadyEnforced)
                }
                PolicyOutcome::Block(classification) => {
                    let decision = match target.kind() {
                        TargetKind::Request => Decision::Reject,
                        TargetKind::Session => Decision::Terminate,
                    };
                    (classification, decision)
                }
            };
        let event = AuditEvent {
            id: AuditId(next_serial(&NEXT_AUDIT)),
            timestamp: SystemTime::now(),
            target,
            origin,
            condition,
            evidence,
            location,
            policy_version: policy::POLICY_VERSION,
            classification,
            decision,
        };
        // Keep the original event and ordering even if a custom recorder
        // unwinds. Panic payloads are not log-safe diagnostic details.
        let recorded = catch_unwind(AssertUnwindSafe(|| self.recorder.record(&event)))
            .unwrap_or_else(|_| Err(RecordError::new("The network audit recorder panicked")));
        if let Err(error) = recorded
            && catch_unwind(AssertUnwindSafe(|| {
                self.emergency.record_failure(&event, &error)
            }))
            .is_err()
        {
            StderrEmergencyLog.record_failure(&event, &error);
        }
        event
    }
}

#[cfg(test)]
mod tests {
    use super::super::executor::{ExecutionError, NetworkExecutor};
    use super::*;
    use vibeshine_network_reporting::ReasonCode;

    #[test]
    fn executor_rejects_authorization_for_a_different_request_or_session() {
        let forbidden = |_| panic!("a mismatched authorization was dispatched");
        let request = TargetId {
            serial: 1,
            kind: TargetKind::Request,
        };
        let session = TargetId {
            serial: 2,
            kind: TargetKind::Session,
        };
        let request_authorization = Enforcement {
            target: request,
            reason: ReasonCode::AuthInvalid,
            audit_id: AuditId(1),
        };
        let session_authorization = Enforcement {
            target: session,
            ..request_authorization
        };

        let mut other_request = NetworkExecutor::new(
            TargetId {
                serial: 3,
                ..request
            },
            forbidden,
        );
        let mut other_session = NetworkExecutor::new(
            TargetId {
                serial: 4,
                ..session
            },
            forbidden,
        );
        assert!(matches!(
            other_request.reject(AuthorizedRejection(request_authorization)),
            Err(ExecutionError::WrongTarget)
        ));
        assert!(matches!(
            other_session.terminate(AuthorizedTermination(session_authorization)),
            Err(ExecutionError::WrongTarget)
        ));
        assert!(other_request.can_enforce() && other_session.can_enforce());

        assert!(matches!(
            other_request.terminate(AuthorizedTermination(Enforcement {
                target: other_request.id(),
                ..session_authorization
            })),
            Err(ExecutionError::WrongTarget)
        ));
        assert!(matches!(
            other_session.reject(AuthorizedRejection(Enforcement {
                target: other_session.id(),
                ..request_authorization
            })),
            Err(ExecutionError::WrongTarget)
        ));
    }
}
