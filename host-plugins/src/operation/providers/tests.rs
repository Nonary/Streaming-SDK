use super::*;
use crate::settings::tests::TempDb;
use std::sync::{Arc, Mutex};
use vibeshine_sdk::stream::{CaptureHooks, VideoHooks};

struct Camera {
    frame: u32,
    closed: Arc<Mutex<Vec<u32>>>,
}

impl CaptureProvider for Camera {
    type Frame = Box<u32>;
    fn capture(&mut self, decision: &mut Decision) -> ProviderResult<Option<Self::Frame>> {
        self.frame += 1;
        decision.fulfill(Ok(
            (!self.frame.is_multiple_of(3)).then(|| Box::new(self.frame))
        ))
    }
    fn cleanup(&mut self) -> CleanupResult {
        self.closed.lock().unwrap().push(self.frame);
        Ok(())
    }
}

#[test]
fn concurrent_capture_sessions_own_their_state_and_cleanup() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let closed = Arc::new(Mutex::new(Vec::new()));
    let mut builder = m.operation::<(), Option<Box<u32>>>("camera", "Camera");
    let released = closed.clone();
    builder
        .replace("virtual", "Virtual", [], move |_, ctx| {
            Ok(capture(
                ctx,
                Camera {
                    frame: 100,
                    closed: released.clone(),
                },
            ))
        })
        .unwrap();
    builder
        .decorate("gain", "Gain", [], |_, _| {
            Ok(
                |item: &mut (), next: Next<'_, (), Option<Box<u32>>>, _: &mut Decision| {
                    let mut result = next.call(item)?;
                    if let Some(value) = result.as_deref_mut() {
                        *value *= 10;
                    }
                    Ok(result)
                },
            )
        })
        .unwrap();
    let operation = builder.register().unwrap();
    m.set_enabled("gain", m.snapshot("gain").unwrap().revision, true)
        .unwrap();
    let open = || {
        operation
            .open_capture(|ctx| {
                let trace = closed.clone();
                ctx.defer_cleanup(move || {
                    trace.lock().unwrap().push(0);
                    Ok(())
                });
                Ok(Camera {
                    frame: 0,
                    closed: closed.clone(),
                })
            })
            .unwrap()
    };
    let mut one = CaptureHooks::default().wrap(open());
    let mut two = open();
    operation
        .select(m.snapshot("camera").unwrap().revision, "virtual")
        .unwrap();
    let mut other = operation
        .open_capture::<Camera>(|_| panic!("owner initialized"))
        .unwrap();
    drop((operation, m));
    let mut decision = Decision::default();
    assert_eq!(one.capture(&mut decision).unwrap().as_deref(), Some(&10));
    assert_eq!(decision, Decision::fulfilled());
    assert_eq!(one.capture(&mut decision).unwrap().as_deref(), Some(&20));
    assert_eq!(two.capture(&mut decision).unwrap().as_deref(), Some(&10));
    assert_eq!(one.capture(&mut decision).unwrap(), None);
    assert_eq!(decision, Decision::fulfilled());
    assert_eq!(
        other.capture(&mut decision).unwrap().as_deref(),
        Some(&1010)
    );
    one.cleanup().unwrap();
    drop(one);
    assert_eq!(*closed.lock().unwrap(), [3, 0]);
    assert_eq!(two.capture(&mut decision).unwrap().as_deref(), Some(&20));
    drop(two);
    other.cleanup().unwrap();
    drop(other);
    assert_eq!(*closed.lock().unwrap(), [3, 0, 2, 0, 101]);
}

struct Encoder(Rc<RefCell<Vec<usize>>>);

impl VideoProvider<Box<u32>> for Encoder {
    type Output = u32;
    fn encode(&mut self, frame: Box<u32>, d: &mut Decision) -> ProviderResult<Option<u32>> {
        self.0
            .borrow_mut()
            .push(std::ptr::from_ref(&*frame) as usize);
        d.fulfill(Ok(Some(*frame * 2)))
    }
    fn cleanup(&mut self) -> CleanupResult {
        self.0.borrow_mut().push(0);
        Ok(())
    }
}

#[test]
fn existing_video_provider_receives_original_allocation_exactly_once() {
    type Frame = Option<Box<u32>>;
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let mut builder = m.operation::<Frame, Option<u32>>("encode", "Encode");
    builder
        .decorate("check", "Check", [], |_, _| {
            Ok(
                |frame: &mut Frame, next: Next<'_, Frame, Option<u32>>, _: &mut Decision| {
                    **frame.as_mut().unwrap() += 1;
                    let result = next.call(frame)?;
                    assert!(frame.is_none());
                    Ok(result)
                },
            )
        })
        .unwrap();
    let op = builder.register().unwrap();
    m.set_enabled("check", m.snapshot("check").unwrap().revision, true)
        .unwrap();
    let events = Rc::new(RefCell::new(vec![]));
    let encoder = op.open_video(|_| Ok(Encoder(events.clone()))).unwrap();
    let mut layer = VideoHooks::default().wrap(encoder);
    let input = Box::new(20);
    let address = std::ptr::from_ref(&*input) as usize;
    let mut d = Decision::default();
    assert_eq!(layer.encode(input, &mut d).unwrap(), Some(42));
    assert_eq!(d, Decision::fulfilled());
    layer.cleanup().unwrap();
    drop(layer);
    assert_eq!(*events.borrow(), [address, 0]);
}

#[test]
fn typed_call_keeps_the_original_error_and_does_not_replay() {
    let db = TempDb::new();
    let m = Manager::new(db.open());
    let op = m.operation::<u8, ()>("send", "Send").register().unwrap();
    let mut live = op
        .bind(|count| {
            *count += 1;
            Err(std::io::Error::from(std::io::ErrorKind::BrokenPipe).into())
        })
        .unwrap();
    let mut count = 0;
    let mut decision = Decision::fulfilled();
    let error = live.call_reported(&mut count, &mut decision).unwrap_err();
    assert_eq!(count, 1);
    assert_eq!(
        error.downcast_ref::<std::io::Error>().unwrap().kind(),
        std::io::ErrorKind::BrokenPipe
    );
    decision.check_result(false).unwrap();
}
