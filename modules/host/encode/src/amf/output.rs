//! One QueryOutput owner at a time. The helper can continue polling while
//! SubmitInput is busy, and the session can query inline for the low-delay path.
use std::{ffi::c_void, num::NonZeroUsize, ptr, sync::Arc, time::Instant};

use vibeshine_sdk::{
    lifecycle::{Cancellation, Helper, ProviderContext},
    logging::{FailureAction, Logger, Warning},
};
use windows::{
    Win32::{Foundation::HANDLE, Graphics::Direct3D11::ID3D11Device},
    core::BOOL,
};

use crate::amf_gate::Runtime;

use super::{
    MAX_ACCESS_UNIT,
    abi::{self, Component, Data, Object, OutputComponent},
    pump_queue::{Observation, Packet, Settlement, Shared},
};

pub(super) use super::pump_queue::Event;
const THREAD_PRIORITY_HIGHEST: i32 = 2;

#[link(name = "kernel32")]
unsafe extern "system" {
    fn GetCurrentThread() -> HANDLE;
    fn SetThreadPriority(thread: HANDLE, priority: i32) -> BOOL;
}

pub(super) struct Source<'a> {
    pub(super) component: &'a Object<Component>,
    pub(super) device: &'a ID3D11Device,
    pub(super) runtime: &'a Runtime,
    pub(super) picture_type: &'static str,
}

impl Source<'_> {
    fn query(&self) -> Observation {
        // Keep the retirement fence armed through the entire observation,
        // including gaps between driver calls and release of packet objects.
        self.runtime.observe(|| self.query_inner())
    }

    fn query_inner(&self) -> Observation {
        let mut pointer = ptr::null_mut::<c_void>();
        // SAFETY: the pump ticket serializes QueryOutput. The vendor permits
        // concurrent SubmitInput. The owner waits for settlement before Terminate.
        let status = self.runtime.observe(|| unsafe {
            (self.component.table().output)(self.component.raw(), &mut pointer)
        });
        let data = unsafe { Object::<Data>::from_raw(pointer) };
        if self.runtime.retirement_quarantined() {
            std::mem::forget(data);
            return Observation::Failure(
                "The retiring AMF output query exceeded the adapter watchdog",
            );
        }
        if let Some(data) = data {
            let packet = self.packet(&data);
            self.release(data);
            return packet.map_or_else(Observation::Failure, Observation::Packet);
        }
        match status {
            abi::EOF => Observation::Eof,
            abi::OK | abi::REPEAT | abi::NEED_MORE_INPUT => Observation::NoOutput {
                immediate: status == abi::NEED_MORE_INPUT,
            },
            _ if self
                .runtime
                .observe(|| unsafe { self.device.GetDeviceRemovedReason() })
                .is_err() =>
            {
                Observation::Failure("AMF output detected loss of the selected D3D11 device")
            }
            _ => Observation::Retry,
        }
    }

    fn release<T>(&self, object: Object<T>) {
        if self.runtime.retirement_quarantined() {
            std::mem::forget(object);
        } else {
            self.runtime.observe(|| drop(object));
        }
    }

    fn packet(&self, data: &Object<Data>) -> Result<Packet, &'static str> {
        const RETIRING: &str = "The retiring AMF output query exceeded the adapter watchdog";
        let pts = self
            .runtime
            .observe(|| unsafe { (data.table().pts)(data.raw()) });
        if self.runtime.retirement_quarantined() {
            return Err(RETIRING);
        }
        let buffer = self.runtime.observe(|| data.query_buffer());
        if self.runtime.retirement_quarantined() {
            if let Some(buffer) = buffer {
                self.release(buffer);
            }
            return Err(RETIRING);
        }
        let buffer = buffer.ok_or("AMF returned output that is not a coded buffer")?;
        let packet = (|| {
            let size = self
                .runtime
                .observe(|| unsafe { (buffer.table().size)(buffer.raw()) });
            if self.runtime.retirement_quarantined() {
                return Err(RETIRING);
            }
            let bytes = self
                .runtime
                .observe(|| unsafe { (buffer.table().native)(buffer.raw()) })
                .cast::<u8>();
            if self.runtime.retirement_quarantined() {
                return Err(RETIRING);
            }
            if size == 0 || size > MAX_ACCESS_UNIT || bytes.is_null() {
                return Err("AMF returned an invalid coded buffer size");
            }
            // SAFETY: the retained AMFBuffer keeps this reported span live until
            // the copy is complete. Only the copied packet crosses threads.
            let bytes = unsafe { std::slice::from_raw_parts(bytes, size) }.to_vec();
            let keyframe = self.runtime.observe(|| data.scalar(self.picture_type));
            if self.runtime.retirement_quarantined() {
                return Err(RETIRING);
            }
            let keyframe = keyframe.ok_or("AMF omitted the coded picture type")? == 0;
            Ok(Packet {
                bytes,
                pts,
                keyframe,
            })
        })();
        // AMF buffer release is a vendor call too. A late return after the
        // watchdog expires must retain the object rather than re-enter AMF.
        self.release(buffer);
        packet
    }
}

struct Job {
    component: Option<OutputComponent>,
    device: ID3D11Device,
    runtime: Runtime,
    picture_type: &'static str,
    logger: Logger,
    settlement: Settlement,
}

impl Job {
    fn run(self, cancel: &Cancellation) {
        if cancel.is_cancelled() {
            return;
        }
        // SAFETY: GetCurrentThread returns the helper's pseudo-handle. It
        // remains valid for this priority change and does not need closing.
        if !unsafe { SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_HIGHEST) }.as_bool() {
            let warning = Warning::new(
                "AMF could not raise its output helper's priority",
                "Windows refused the requested thread priority",
                "GPU output continues at the helper's current priority.",
            )
            .for_operation("encoder.amf", FailureAction::Degrade);
            let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                self.logger.record_warning(warning)
            }));
        }
        let shared = &self.settlement.0;
        let source = Source {
            component: self.component.as_ref().unwrap().get(),
            device: &self.device,
            runtime: &self.runtime,
            picture_type: self.picture_type,
        };
        shared.run(cancel, || source.query());
    }
}

impl Drop for Job {
    fn drop(&mut self) {
        if self.runtime.retirement_quarantined() {
            std::mem::forget(self.component.take());
        } else {
            self.runtime.observe(|| drop(self.component.take()));
        }
    }
}

pub(super) struct OutputPump {
    shared: Arc<Shared>,
    helper: Option<Helper<Job>>,
}

impl OutputPump {
    pub(super) fn start(
        context: &ProviderContext,
        source: Source<'_>,
        component: OutputComponent,
        lookahead: usize,
        max_failures: u64,
        query_timeout_supported: bool,
    ) -> Result<Self, &'static str> {
        let shared = Shared::new(lookahead, max_failures, query_timeout_supported);
        let helper = context
            .spawn_helper(NonZeroUsize::MIN, Job::run)
            .map_err(|_| "The AMF output helper could not start")?;
        helper
            .try_send(Job {
                component: Some(component),
                device: source.device.clone(),
                runtime: source.runtime.clone(),
                picture_type: source.picture_type,
                logger: context.logger().clone(),
                settlement: Settlement(shared.clone()),
            })
            .map_err(|_| "The AMF output helper could not accept its query loop")?;
        Ok(Self {
            shared,
            helper: Some(helper),
        })
    }

    pub(super) fn accepted(&self, wake: bool) {
        self.shared.accepted(wake);
    }

    pub(super) fn request(&self) {
        self.shared.request();
    }

    pub(super) fn start_drain(&self) {
        self.shared.start_drain();
    }

    pub(super) fn take_ready(&self) -> Option<Event> {
        self.shared.take_ready()
    }

    pub(super) fn has_ready(&self) -> bool {
        self.shared.has_ready()
    }

    pub(super) fn wait_ready(
        &self,
        deadline: Instant,
        cancel: &Cancellation,
        inline_source: Option<Source<'_>>,
    ) -> Option<Event> {
        self.shared.wait_ready(
            deadline,
            cancel,
            inline_source.map(|source| move || source.query()),
        )
    }

    pub(super) fn close(&mut self) {
        let Some(helper) = self.helper.take() else {
            return;
        };
        self.shared.stop();
        drop(helper);
        // If a native query hangs, bounded host retirement leaves the same
        // session worker holding its AMF context and source leases.
        self.shared.wait_for_settlement();
    }
}

impl Drop for OutputPump {
    fn drop(&mut self) {
        self.close();
    }
}
