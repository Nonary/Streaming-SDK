use super::*;
use std::time::Duration;

/// A single-use continuation, borrowed only while the decorator is running.
/// Call with a short reborrow so the same buffer can also be used after return.
pub struct Next<'a, T: ?Sized, R>(&'a mut dyn FnMut(&mut T) -> ProviderResult<R>);

impl<T: ?Sized, R> Next<'_, T, R> {
    pub fn call(self, item: &mut T) -> ProviderResult<R> {
        (self.0)(item)
    }
}

/// One open stream. Leave this on the thread owning the callbacks and buffers.
pub struct Active<'a, T: ?Sized, R> {
    pub(super) decorators: Vec<Live<Box<Decorator<T, R>>>>,
    pub(super) selected: String,
    pub(super) provider: Option<Live<Box<Provider<'a, T, R>>>>,
    pub(super) revision: u64,
    pub(super) skipped: Vec<Failure>,
    pub(super) delivered: fn(&R) -> bool,
}

#[derive(Default)]
struct Report {
    decision: Decision,
    failure: Option<(String, Option<&'static str>)>,
}

impl<T: ?Sized, R> Active<'_, T, R> {
    /// ID of the selected terminal and revision of the selector at open.
    pub fn selected(&self) -> (&str, u64) {
        (&self.selected, self.revision)
    }

    pub fn decorators(&self) -> impl ExactSizeIterator<Item = (&str, u64)> {
        self.decorators.iter().map(|d| (d.id.as_str(), d.revision))
    }

    /// Stop the outermost decorator first and release the provider last.
    /// Called automatically on drop or an invalid terminal outcome.
    pub fn close(&mut self) {
        for hook in self.decorators.drain(..) {
            drop(hook);
        }
        self.provider.take();
    }

    pub fn is_closed(&self) -> bool {
        self.provider.is_none()
    }

    /// Optional decorators that could not initialize during open.
    pub fn skipped(&self) -> &[Failure] {
        &self.skipped
    }

    /// Invoke the pipeline once. On error discard the partial result. A failing
    /// optional decorator retires for future items. A terminal panic or broken
    /// outcome requires a new open. There is no automatic replay of this call.
    pub fn call(&mut self, item: &mut T) -> Result<Completion<R>, Failure> {
        let mut report = Report::default();
        let Some(provider) = self.provider.as_mut() else {
            return Err(Failure {
                id: self.selected.clone(),
                decision: Decision::explained(
                    &diagnostic_logger(&self.selected),
                    Warning::new(
                        "The host operation is closed",
                        "The selected provider has retired",
                        "The application must open a new stream before submitting work",
                    )
                    .for_operation("operation.call", FailureAction::FailOperation),
                ),
                cause: "provider retired".into(),
                violation: None,
            });
        };
        let result = dispatch(
            &mut self.decorators,
            provider,
            item,
            self.delivered,
            &mut report,
        );
        if provider.retired {
            self.close();
        } else {
            self.decorators.retain(|hook| !hook.retired);
        }
        match result {
            Ok(result) => Ok(Completion {
                result,
                decision: report.decision,
            }),
            Err(cause) => {
                let (id, violation) = report.failure.expect("a failed call has an origin");
                Err(Failure {
                    id,
                    violation,
                    decision: report.decision,
                    cause,
                })
            }
        }
    }
}

impl<T: ?Sized, R> Drop for Active<'_, T, R> {
    fn drop(&mut self) {
        self.close();
    }
}

fn dispatch<T: ?Sized, R>(
    decorators: &mut [Live<Box<Decorator<T, R>>>],
    provider: &mut Live<Box<Provider<'_, T, R>>>,
    item: &mut T,
    delivered: fn(&R) -> bool,
    report: &mut Report,
) -> ProviderResult<R> {
    let mut decision = Decision::default();
    let Some((hook, rest)) = decorators.split_first_mut() else {
        let activity = provider
            .trace
            .action("provider.call", Duration::from_secs(1));
        let _scope = activity.enter();
        let run = provider.callback.as_mut().expect("active provider");
        let result = match catch_unwind(AssertUnwindSafe(|| run(item, &mut decision))) {
            Ok(result) => provider.checked(result, decision, report, false),
            Err(_) => provider.reject(report, "The selected provider panicked"),
        };
        activity.result(&result);
        return result;
    };
    let activity = hook.trace.action("hook.call", Duration::from_secs(1));
    let _scope = activity.enter();
    let mut forwarded = None;
    let mut next = |item: &mut T| {
        activity.mark("continuation.start");
        let result = dispatch(rest, provider, item, delivered, report);
        activity.mark("continuation.complete");
        forwarded = Some(result.as_ref().ok().map(delivered));
        result
    };
    let run = hook.callback.as_mut().expect("active decorator");
    let result = match catch_unwind(AssertUnwindSafe(|| {
        run(item, Next(&mut next), &mut decision)
    })) {
        Err(_) => hook.reject(report, "A decorator panicked"),
        Ok(result) => {
            let inherited = forwarded.is_some_and(|before| {
                decision.forward(
                    std::mem::take(&mut report.decision),
                    before == result.as_ref().ok().map(delivered),
                )
            });
            if inherited {
                report.decision = decision;
                result
            } else {
                hook.checked(result, decision, report, true)
            }
        }
    };
    activity.result(&result);
    result
}

impl<F> Live<F> {
    fn checked<R>(
        &mut self,
        result: ProviderResult<R>,
        decision: Decision,
        report: &mut Report,
        optional: bool,
    ) -> ProviderResult<R> {
        if let Err(reason) = decision.check_result(result.is_ok()) {
            return self.reject(report, reason);
        }
        report.decision = decision;
        report.failure = result.is_err().then(|| (self.id.clone(), None));
        self.retired = optional && result.is_err();
        result
    }

    fn reject<R>(&mut self, report: &mut Report, reason: &'static str) -> ProviderResult<R> {
        self.retired = true;
        report.failure = Some((self.id.clone(), Some(reason)));
        report.decision = Decision::explained(
            self.scope.context().logger(),
            Warning::new(
                "Host operation violated its contract",
                reason,
                "Discard the item. This implementation is retired for the stream.",
            )
            .for_operation("operation.call", FailureAction::FailOperation),
        );
        Err(reason.into())
    }
}
