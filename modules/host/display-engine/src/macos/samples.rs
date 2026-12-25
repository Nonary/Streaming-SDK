//! Test-only native frames. No display is enumerated and no stream is started.
use super::*;

#[link(name = "vibeshine_capture_samples", kind = "static")]
#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    fn vs_mac_test_receiver(width: u32, height: u32) -> *mut c_void;
    fn vs_mac_test_emit(
        receiver: *mut c_void,
        width: u32,
        height: u32,
        status: i32,
        timestamp: i64,
        format: u32,
    ) -> i32;
}

pub(super) const NV12: u32 = u32::from_be_bytes(*b"420v");

impl MacCapture {
    /// Make a one-frame offscreen source for native integration tests. The
    /// generated NV12 IOSurface goes through the real Core Media delegate.
    /// This helper requires the `test-capture` feature or an SDK unit test.
    pub fn test_pattern(
        width: u32,
        height: u32,
        context: &ProviderContext,
    ) -> ProviderResult<Self> {
        context.reserve(ResourceReuse::Independent)?;
        let source = Self::test_receiver(width, height, context.logger().clone())?;
        source.test_emit(0, 123_000_000, NV12)?;
        Ok(source)
    }

    pub(super) fn test_receiver(width: u32, height: u32, logger: Logger) -> ProviderResult<Self> {
        if !valid_size(width, height) {
            return Err("Invalid macOS test pattern dimensions".into());
        }
        // SAFETY: The fixture returns a retained receiver for cleanup to consume.
        let session = NonNull::new(unsafe { vs_mac_test_receiver(width, height) })
            .ok_or("ScreenCaptureKit test receiver unavailable")?;
        Ok(Self {
            session: Some(session),
            width,
            height,
            sequence: 0,
            last_status: OK,
            logger,
        })
    }

    pub(super) fn test_emit(&self, status: i32, timestamp: i64, format: u32) -> ProviderResult<()> {
        let session = self.session.ok_or("The test receiver is closed")?;
        // SAFETY: This private helper is called synchronously on the receiver's
        // thread with the receiver alive and validated output dimensions.
        let ok = unsafe {
            vs_mac_test_emit(
                session.as_ptr(),
                self.width,
                self.height,
                status,
                timestamp,
                format,
            )
        };
        if ok == 0 {
            return Err("Could not emit a synthetic Core Media sample".into());
        }
        Ok(())
    }
}
