//! Linux session workers subscribe through the shared host interface registry.
use super::{Extensions, events::merge};
use crate::interfaces::{Grant, SessionInterfaces, SessionMonitor};
use std::sync::Arc;
use vibeshine_sdk::{
    interfaces::{InterfaceError, extensions::Answer},
    lifecycle::ProviderContext,
    logging::{FailureAction, Logger, Warning},
    outcome::Decision,
    session::{EVENT, PREPARE, SessionEvent, SessionHooks, StreamInfo, StreamPlan},
    stream::ProviderResult,
};

// This is the SDK session worker protocol's built-in caller identity.
// Worker routes compare the qualified name to session::worker::MOONLIGHT.
const CALLER: &str = "moonlight";

impl Extensions {
    /// Enable a shared view of this registry's primary session.
    pub fn enable_monitor(&mut self) -> SessionMonitor {
        self.listeners.monitor.get_or_insert_default().clone()
    }

    /// Return the current monitor without enabling one.
    pub fn monitor(&self) -> Option<&SessionMonitor> {
        self.listeners.monitor.as_ref()
    }

    /// For a secondary session, call this on a clone before [`Self::begin`].
    /// Its hooks still run without replacing the primary session snapshot.
    pub fn disable_monitor(&mut self) {
        self.listeners.monitor = None;
    }

    /// Register the host's read-only session view before sharing the graph.
    /// Each reader still needs the corresponding interface grant.
    pub fn register_monitor(&mut self, graph: &mut SessionInterfaces) -> Result<(), crate::Error> {
        graph.register_session_monitor(self.enable_monitor())
    }

    /// Subscribe to the graph's configured session hooks. A graph with only
    /// other hooks or monitor readers requires no extra listener. An invalid
    /// graph returns an error. A listener startup failure logs a warning and
    /// leaves unrelated services in the graph available.
    pub fn attach_graph(
        &mut self,
        graph: Arc<SessionInterfaces>,
        logger: &Logger,
    ) -> Result<(), crate::Error> {
        if graph.hook_grants(PREPARE.name()).is_some() || graph.hook_grants(EVENT.name()).is_some()
        {
            let hooks = SessionPlugins::from_shared(graph)?;
            self.add_session_hooks(hooks, logger);
        }
        Ok(())
    }
}

/// A session listener backed by operator-selected workers and built-ins.
/// Use [`Extensions::attach_graph`] to share the graph with other services.
pub struct SessionPlugins {
    interfaces: Arc<SessionInterfaces>,
    grants: Vec<Grant>,
    prepare: bool,
    event: bool,
}

impl SessionPlugins {
    pub fn new(interfaces: SessionInterfaces) -> Result<Self, crate::Error> {
        Self::from_shared(Arc::new(interfaces))
    }

    fn from_shared(interfaces: Arc<SessionInterfaces>) -> Result<Self, crate::Error> {
        let prepare = interfaces.hook_grants(PREPARE.name());
        let event = interfaces.hook_grants(EVENT.name());
        let enabled = (prepare.is_some(), event.is_some());
        let grants: Vec<_> = prepare.into_iter().chain(event).flatten().collect();
        if grants.is_empty() {
            return Err("No recognized session hooks are configured".into());
        }
        interfaces.builtin(CALLER, &grants)?;
        Ok(Self {
            interfaces,
            grants,
            prepare: enabled.0,
            event: enabled.1,
        })
    }

    fn report<T>(
        &self,
        logger: &Logger,
        operation: &'static str,
        decision: &mut Decision,
        replies: Result<Vec<Answer<T>>, InterfaceError>,
        mut accept: impl FnMut(T, Option<u64>) -> Option<Decision>,
    ) {
        let mut failed = false;
        let mut forwarded = None;
        let mut warn = |reason: &str, audit_id| {
            let reason = reason.trim();
            let reason = &reason[..reason.floor_char_boundary(256)];
            let mut warning = Warning::new(
                "A session plugin did not return a usable result",
                reason,
                "The host skips this contribution and keeps the other session hooks",
            )
            .for_operation(operation, FailureAction::Degrade);
            warning.audit_id = audit_id;
            let explanation = Decision::explained(logger, warning);
            if !failed {
                *decision = explanation;
                failed = true;
            }
        };
        match replies {
            Err(error) => warn(error.reason(), None),
            Ok(replies) => {
                for answer in replies {
                    match answer.reply {
                        Err(error) => warn(error.reason(), None),
                        Ok(reply) => {
                            let audit = reply.decision.explanation().and_then(|w| w.audit_id);
                            match reply.result {
                                Err(error) => {
                                    let reason = reply
                                        .decision
                                        .explanation()
                                        .map_or(error.reason(), |warning| warning.reason.as_str());
                                    warn(reason, audit)
                                }
                                Ok(value) => match reply.decision.check_result(true) {
                                    Ok(()) => {
                                        let correction = accept(value, audit);
                                        if forwarded.is_none() {
                                            forwarded = correction.or_else(|| {
                                                reply
                                                    .decision
                                                    .explanation()
                                                    .is_some()
                                                    .then_some(reply.decision)
                                            });
                                        }
                                    }
                                    Err(cause) => warn(cause, audit),
                                },
                            }
                        }
                    }
                }
            }
        }
        if !failed {
            *decision = forwarded.unwrap_or_else(Decision::fulfilled);
        }
    }
}

impl SessionHooks for SessionPlugins {
    fn prepare(
        &mut self,
        info: &StreamInfo,
        context: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<StreamPlan> {
        let mut plan = StreamPlan::default();
        if !self.prepare {
            return decision.fulfill(Ok(plan));
        }
        let replies = self
            .interfaces
            .builtin(CALLER, &self.grants)
            .map_err(|_| InterfaceError::Unavailable)
            .and_then(|host| PREPARE.broadcast(&host, info));
        self.report(
            context.logger(),
            PREPARE.name(),
            decision,
            replies,
            |contribution, audit| merge(&mut plan, contribution, context.logger(), audit),
        );
        Ok(plan)
    }

    fn event(
        &mut self,
        event: &SessionEvent,
        context: &ProviderContext,
        decision: &mut Decision,
    ) -> ProviderResult<()> {
        if !self.event {
            return decision.fulfill(Ok(()));
        }
        let replies = self
            .interfaces
            .builtin(CALLER, &self.grants)
            .map_err(|_| InterfaceError::Unavailable)
            .and_then(|host| EVENT.broadcast(&host, event));
        self.report(
            context.logger(),
            EVENT.name(),
            decision,
            replies,
            |(), _| None,
        );
        Ok(())
    }
}
