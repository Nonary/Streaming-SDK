//! Bounded staging shared only by the action and segment handlers of one
//! router. A single worker thread serializes calls but requests can interleave.
use super::*;
use std::{
    cell::RefCell,
    rc::Rc,
    time::{Duration, Instant},
};

type Key = (u64, String, String);
struct Buffer {
    started: Instant,
    body: Vec<u8>,
    // A read cursor marks a completed response. An upload cannot read it.
    read: Option<usize>,
}

#[derive(Default)]
struct Buffers(BTreeMap<Key, Buffer>);
impl Buffers {
    fn expire(&mut self) {
        // The host can abandon work without re-entering the worker on
        // revocation or timeout. No partial upload can reach a provider.
        self.0
            .retain(|_, b| b.started.elapsed() < Duration::from_secs(5));
    }

    fn reserve(
        &mut self,
        key: Key,
        body: Vec<u8>,
        read: Option<usize>,
    ) -> Result<(), InterfaceError> {
        if self.0.len() >= 4 || self.0.contains_key(&key) {
            return Err(InterfaceError::Busy);
        }
        self.0.insert(
            key,
            Buffer {
                started: Instant::now(),
                body,
                read,
            },
        );
        Ok(())
    }

    fn segment(&mut self, s: Segment) -> Result<Vec<u8>, InterfaceError> {
        self.expire();
        let key = (s.id, s.operation, s.device_handle);
        let invalid = InterfaceError::InvalidPayload;
        if let Some(bytes) = s.bytes {
            if bytes.is_empty() || bytes.len() > CHUNK || s.offset > MAX_BODY - bytes.len() {
                return Err(invalid);
            }
            if s.offset == 0 {
                self.reserve(key, bytes, None)?;
            } else {
                let b = self.0.get_mut(&key).ok_or(invalid)?;
                if b.read.is_some() || b.body.len() != s.offset {
                    return Err(invalid);
                }
                b.body.extend(bytes);
            }
            Ok(Vec::new())
        } else {
            let b = self.0.get_mut(&key).ok_or(invalid)?;
            if b.read != Some(s.offset) || s.offset >= b.body.len() {
                return Err(invalid);
            }
            let end = (s.offset + CHUNK).min(b.body.len());
            let bytes = b.body[s.offset..end].to_vec();
            b.read = Some(end);
            if end == b.body.len() {
                self.0.remove(&key);
            }
            Ok(bytes)
        }
    }

    fn action(
        &mut self,
        p: &dyn Protocol,
        mut r: ActionRequest,
        l: &Logger,
        d: &mut Decision,
    ) -> Result<Action, InterfaceError> {
        self.expire();
        let Some(t) = r.transfer.take() else {
            r.unpack_datagrams()?;
            return Ok(p.action(&r, l, d));
        };
        let key = (t.id, r.operation.clone(), r.device_handle.clone());
        let limit = if r.control { MAX_PACKET } else { MAX_BODY };
        if r.body.len() > if t.catalog { MAX_INLINE } else { 0 }
            || r.size > limit
            || !(1..=limit).contains(&t.max_reply)
            || r.catalog.is_some()
            || t.catalog && (r.control || r.size == 0)
        {
            return Err(InterfaceError::InvalidPayload);
        }
        if r.size > 0 {
            let b = self.0.remove(&key).ok_or(InterfaceError::InvalidPayload)?;
            if b.read.is_some() || b.body.len() != r.size {
                return Err(InterfaceError::InvalidPayload);
            }
            if t.catalog {
                let page: LibraryPage =
                    serde_json::from_slice(&b.body).map_err(|_| InterfaceError::InvalidPayload)?;
                if page.offset != 0 || page.total != page.entries.len() {
                    return Err(InterfaceError::InvalidPayload);
                }
                r.catalog = Some(page);
                r.size = r.body.len();
            } else {
                r.body = b.body;
            }
        } else if self.0.contains_key(&key) || self.0.len() >= 4 {
            return Err(InterfaceError::Busy);
        }
        r.unpack_datagrams()?;
        // Never replay this operation, including on insufficient output space.
        match p.action(&r, l, d) {
            Action::Emit { .. } if !r.control => Err(InterfaceError::InvalidPayload),
            Action::Respond(_) if r.control => Err(InterfaceError::InvalidPayload),
            Action::Emit { body, .. } if body.len() > t.max_reply => {
                Err(InterfaceError::LimitExceeded)
            }
            Action::Emit {
                channel,
                kind,
                body,
            } if body.len() > MAX_INLINE => {
                let size = body.len();
                self.reserve(key, body, Some(0))?;
                Ok(Action::PacketDownload {
                    channel,
                    kind,
                    size,
                })
            }
            Action::Respond(head) if head.body.len() > t.max_reply => {
                Err(InterfaceError::LimitExceeded)
            }
            Action::Respond(mut head) if head.body.len() > MAX_INLINE => {
                let size = head.body.len();
                self.reserve(key, std::mem::take(&mut head.body), Some(0))?;
                Ok(Action::Download { head, size })
            }
            Action::Download { .. } | Action::PacketDownload { .. } => {
                Err(InterfaceError::InvalidPayload)
            }
            other => Ok(other),
        }
    }
}

fn failure(log: &Logger, d: &mut Decision, op: &str, error: InterfaceError) {
    let mut warning = Warning::new(
        "Object exchange incomplete",
        error.reason(),
        "The client receives no confirmed object. A submitted action will not be repeated",
    )
    .for_operation(op, FailureAction::FailOperation);
    warning.audit_id = d.explanation().and_then(|w| w.audit_id);
    *d = Decision::explained(log, warning);
}

pub(super) fn register(
    router: &mut Router<'static>,
    provider: Arc<dyn Protocol>,
) -> Result<(), InterfaceError> {
    let pending = Rc::new(RefCell::new(Buffers::default()));
    let segments = pending.clone();
    router.add_with_context(SEGMENT, move |caller, input, ctx, d| {
        authorize(caller, SEGMENT.operation, ctx.logger(), d)?;
        segments
            .borrow_mut()
            .segment(input)
            .map(|v| d.fulfill(v))
            .inspect_err(|error| failure(ctx.logger(), d, SEGMENT.operation, *error))
    })?;
    router.add_with_context(ACTION.method, move |caller, input, ctx, d| {
        authorize(caller, ACTION.method.operation, ctx.logger(), d)?;
        pending
            .borrow_mut()
            .action(provider.as_ref(), input, ctx.logger(), d)
            .inspect_err(|error| failure(ctx.logger(), d, ACTION.method.operation, *error))
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{interfaces::worker::Invocation, lifecycle::ProviderScope};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Echo(Arc<AtomicUsize>);
    impl Protocol for Echo {
        fn manifest(&self) -> Manifest {
            Manifest::default()
        }
        fn action(&self, r: &ActionRequest, _: &Logger, d: &mut Decision) -> Action {
            self.0.fetch_add(1, Ordering::Relaxed);
            assert!(r.transfer.is_none());
            assert_eq!(r.size, r.body.len());
            d.fulfill(Action::Respond(Response::new(
                Content::Binary,
                r.body.clone(),
            )))
        }
    }

    fn segment(id: u64, offset: usize, bytes: Option<Vec<u8>>) -> Segment {
        Segment {
            id,
            offset,
            bytes,
            device_handle: "a".into(),
            operation: "layout.write".into(),
        }
    }

    #[test]
    fn incomplete_or_cross_device_fragments_never_run_a_handler() {
        let scope = ProviderScope::new(Logger::new(|_| Err(std::io::Error::other("offline"))));
        let calls = Arc::new(AtomicUsize::new(0));
        let mut router = router(Echo(calls.clone())).unwrap();
        let mut invoke = |caller: &str, op: &str, payload: String| {
            let reply = router
                .dispatch_reported(
                    Invocation {
                        caller: caller.into(),
                        operation: op.into(),
                        payload,
                    },
                    &scope.context(),
                )
                .unwrap();
            reply.decision.check_result(reply.result.is_ok()).unwrap();
            reply.result
        };
        let frame = |s: &Segment| serde_json::to_string(s).unwrap();
        let action = |device: &str| {
            serde_json::to_string(&ActionRequest {
                size: CHUNK + 1,
                device_handle: device.into(),
                operation: "layout.write".into(),
                transfer: Some(Transfer {
                    catalog: false,
                    id: 5,
                    max_reply: MAX_BODY,
                }),
                ..Default::default()
            })
            .unwrap()
        };
        let first = segment(5, 0, Some(vec![255; CHUNK]));
        assert!(invoke("builtin:other", SEGMENT.operation, frame(&first)).is_err());
        invoke(CALLER, SEGMENT.operation, frame(&first)).unwrap();
        assert!(invoke(CALLER, SEGMENT.operation, frame(&first)).is_err());
        assert!(invoke(CALLER, ACTION.method.operation, action("b")).is_err());
        assert!(
            invoke(
                CALLER,
                SEGMENT.operation,
                frame(&segment(5, 1, Some(vec![4])))
            )
            .is_err()
        );
        assert!(invoke(CALLER, ACTION.method.operation, action("a")).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        invoke(CALLER, SEGMENT.operation, frame(&first)).unwrap();
        invoke(
            CALLER,
            SEGMENT.operation,
            frame(&segment(5, CHUNK, Some(vec![8]))),
        )
        .unwrap();
        let result = invoke(CALLER, ACTION.method.operation, action("a")).unwrap();
        assert!(
            matches!(serde_json::from_str::<Action>(&result).unwrap(), Action::Download{head,size} if head.body.is_empty() && size==CHUNK+1)
        );
        let mut other = segment(5, 0, None);
        other.device_handle = "b".into();
        assert!(invoke(CALLER, SEGMENT.operation, frame(&other)).is_err());
        let read = |offset| frame(&segment(5, offset, None));
        let part = invoke(CALLER, SEGMENT.operation, read(0)).unwrap();
        assert_eq!(
            serde_json::from_str::<Vec<u8>>(&part).unwrap(),
            vec![255; CHUNK]
        );
        assert!(invoke(CALLER, SEGMENT.operation, read(0)).is_err());
        assert_eq!(
            invoke(CALLER, SEGMENT.operation, read(CHUNK)).unwrap(),
            "[8]"
        );
        assert!(invoke(CALLER, SEGMENT.operation, read(CHUNK)).is_err());
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn invalid_library_frames_are_rejected_before_the_next_healthy_action() {
        let calls = Arc::new(AtomicUsize::new(0));
        let provider = Echo(calls.clone());
        let log = Logger::new(|_| Err(std::io::Error::other("offline")));
        let mut buffers = Buffers::default();
        let mut deliver = |body: Vec<u8>| {
            let request = ActionRequest {
                size: body.len(),
                operation: "layout.write".into(),
                device_handle: "a".into(),
                transfer: Some(Transfer {
                    id: 5,
                    catalog: true,
                    max_reply: MAX_BODY,
                }),
                ..Default::default()
            };
            buffers.segment(segment(5, 0, Some(body))).unwrap();
            buffers.action(&provider, request, &log, &mut Decision::default())
        };
        assert!(deliver(b"{".to_vec()).is_err());
        for (offset, total) in [(0, 1), (1, 0)] {
            let page = LibraryPage {
                offset,
                total,
                ..Default::default()
            };
            assert!(deliver(serde_json::to_vec(&page).unwrap()).is_err());
        }
        assert_eq!(calls.load(Ordering::Relaxed), 0);
        let valid = deliver(serde_json::to_vec(&LibraryPage::default()).unwrap()).unwrap();
        assert!(matches!(valid, Action::Respond(response) if response.body.is_empty()));
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn abandoned_objects_do_not_grow_the_queue_or_survive_expiry() {
        let mut buffers = Buffers::default();
        let push = |n| segment(n, 0, Some(vec![1]));
        for n in 0..4 {
            buffers.segment(push(n)).unwrap();
        }
        assert_eq!(buffers.segment(push(4)), Err(InterfaceError::Busy));
        for b in buffers.0.values_mut() {
            b.started -= Duration::from_secs(6);
        }
        assert!(buffers.segment(segment(1, 1, Some(vec![2]))).is_err());
        buffers.segment(push(4)).unwrap();
        assert_eq!(buffers.0.len(), 1);
    }
}
