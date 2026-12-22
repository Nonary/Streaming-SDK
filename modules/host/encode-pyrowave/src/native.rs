//! PyroWave 1.0 C API. Keep one device and encoder on the provider's thread.
//!
//! The declarations match the headers in Canary
//! b8e976613424391de207a79cc8dc6685f312682f, PyroWave a32b05e03d70826b19d4d11ff74fe166ed74371b.
#![allow(unsafe_code)]

use libloading::Library;
use std::{ffi::c_void, mem::ManuallyDrop, path::Path, ptr};
use vibeshine_sdk::lifecycle::ProviderContext;
#[cfg(target_os = "linux")]
use vibeshine_sdk::{lifecycle::CleanupFailure, logging::Logger};

pub(super) type Handle = *mut c_void;
type NativeResult<T> = Result<T, &'static str>;

#[repr(C)]
struct EncoderInfo {
    device: Handle,
    width: i32,
    height: i32,
    chroma: i32,
}

#[repr(C)]
pub(super) struct CpuBuffer {
    pub data: [*mut c_void; 3],
    pub stride: [usize; 3],
    pub size: [usize; 3],
    pub width: i32,
    pub height: i32,
    pub format: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
pub(super) struct Packet {
    pub offset: usize,
    pub size: usize,
}

#[repr(C)]
struct RateControl {
    maximum_bitstream_size: usize,
}

const MAX_FRAME_BYTES: usize = 16 * 1024 * 1024;
#[cfg(target_os = "linux")]
type TryDestroyDevice = unsafe extern "C" fn(Handle, u32) -> u32;

pub(super) struct Api {
    pub library: Library,
    create_device: unsafe extern "C" fn(*mut Handle) -> i32,
    create_device_by_compat: unsafe extern "C" fn(
        u32,
        u32,
        *const [u8; 16],
        *const [u8; 16],
        *const [u8; 8],
        i32,
        *mut Handle,
    ) -> i32,
    destroy_device: unsafe extern "C" fn(Handle),
    #[cfg(target_os = "linux")]
    try_destroy_device: Option<TryDestroyDevice>,
    create_encoder: unsafe extern "C" fn(*const EncoderInfo, *mut Handle) -> i32,
    destroy_encoder: unsafe extern "C" fn(Handle),
    encode: unsafe extern "C" fn(Handle, *const CpuBuffer, *const RateControl) -> i32,
    count: unsafe extern "C" fn(Handle, usize, *mut usize) -> i32,
    raw: unsafe extern "C" fn(
        Handle,
        *mut *const c_void,
        *mut usize,
        *mut *const c_void,
        *mut usize,
    ) -> i32,
    packetize:
        unsafe extern "C" fn(Handle, *mut Packet, usize, *mut usize, *mut c_void, usize) -> i32,
}

impl Api {
    fn load(path: &Path) -> NativeResult<Self> {
        if !path.is_absolute() || !path.is_file() {
            return Err(
                "The trusted startup configuration must name an installed PyroWave library",
            );
        }
        if !cfg!(target_endian = "little") {
            return Err("The PyroWave provider requires a little-endian host");
        }
        // SAFETY: the operator chooses this executable dependency at startup.
        // All borrowed function pointers are kept inside the owning library.
        unsafe {
            let library =
                Library::new(path).map_err(|_| "The PyroWave library could not be loaded")?;
            let version = library
                .get::<unsafe extern "C" fn(*mut u32, *mut u32, *mut u32)>(
                    b"pyrowave_get_api_version\0",
                )
                .map_err(|_| "The PyroWave library has no API version entry point")?;
            let (mut major, mut minor, mut patch) = (0, 0, 0);
            version(&mut major, &mut minor, &mut patch);
            if (major, minor, patch) != (1, 0, 0) {
                return Err("The PyroWave library does not implement the supported 1.0.0 C API");
            }
            macro_rules! load {
                ($name:literal) => {
                    *library.get(concat!($name, "\0").as_bytes()).map_err(
                        |_| "The PyroWave library is missing a required 1.0.0 entry point",
                    )?
                };
            }
            Ok(Self {
                create_device: load!("pyrowave_create_default_device"),
                create_device_by_compat: load!("pyrowave_create_device_by_compat"),
                destroy_device: load!("pyrowave_device_destroy"),
                #[cfg(target_os = "linux")]
                try_destroy_device: library
                    .get::<TryDestroyDevice>(b"pyrowave_vibeshine_try_destroy_device_v1\0")
                    .ok()
                    .map(|destroy| *destroy),
                create_encoder: load!("pyrowave_encoder_create"),
                destroy_encoder: load!("pyrowave_encoder_destroy"),
                encode: load!("pyrowave_encoder_encode_cpu"),
                count: load!("pyrowave_encoder_compute_num_packets"),
                raw: load!("pyrowave_encoder_get_mapped_raw_bitstream"),
                packetize: load!("pyrowave_encoder_packetize"),
                library,
            })
        }
    }
}

#[derive(Clone, Copy)]
pub(super) enum Adapter {
    Default,
    Uuid([u8; 16]),
    #[cfg(target_os = "linux")]
    DrmRenderNode((i64, i64)),
    #[cfg(target_os = "windows")]
    Luid([u8; 8]),
    #[cfg(target_os = "windows")]
    Capture(crate::windows::preflight::AdapterIdentity),
}

pub(super) struct Encoder {
    pub api: ManuallyDrop<Api>,
    pub device: Handle,
    pub handle: Handle,
    abandoned: bool,
    #[cfg(target_os = "linux")]
    logger: Logger,
}

impl Encoder {
    pub fn open(
        path: &Path,
        adapter: Adapter,
        width: i32,
        height: i32,
        yuv444: bool,
        context: &ProviderContext,
    ) -> NativeResult<Self> {
        let api = Api::load(path)?;
        Self::open_api(api, adapter, width, height, yuv444, context)
    }

    fn open_api(
        api: Api,
        adapter: Adapter,
        width: i32,
        height: i32,
        yuv444: bool,
        context: &ProviderContext,
    ) -> NativeResult<Self> {
        let mut encoder = Self {
            api: ManuallyDrop::new(api),
            device: ptr::null_mut(),
            handle: ptr::null_mut(),
            abandoned: false,
            #[cfg(target_os = "linux")]
            logger: context.logger().clone(),
        };
        // SAFETY: the selected UUID and output storage are live for this call.
        let create_uuid_device = |uuid, device| unsafe {
            (encoder.api.create_device_by_compat)(0, 0, uuid, ptr::null(), ptr::null(), 256, device)
        };
        let result = match adapter {
            // SAFETY: the out pointer is initialized and the library stays loaded.
            Adapter::Default => unsafe { (encoder.api.create_device)(&mut encoder.device) },
            Adapter::Uuid(uuid) => create_uuid_device(&uuid, &mut encoder.device),
            #[cfg(target_os = "linux")]
            Adapter::DrmRenderNode(node) => {
                let uuid = crate::linux::render_node_uuid(&encoder.api.library, node)?;
                create_uuid_device(&uuid, &mut encoder.device)
            }
            #[cfg(target_os = "windows")]
            Adapter::Luid(luid) => unsafe {
                (encoder.api.create_device_by_compat)(
                    0,
                    0,
                    ptr::null(),
                    ptr::null(),
                    &luid,
                    256,
                    &mut encoder.device,
                )
            },
            #[cfg(target_os = "windows")]
            Adapter::Capture(identity) => unsafe {
                (encoder.api.create_device_by_compat)(
                    0,
                    0,
                    &identity.device_uuid,
                    &identity.driver_uuid,
                    &identity.luid,
                    256,
                    &mut encoder.device,
                )
            },
        };
        if result != 0 || encoder.device.is_null() {
            if !encoder.device.is_null() {
                encoder.defer_cleanup(context);
            }
            return Err("The PyroWave library could not open the selected Vulkan device");
        }
        let info = EncoderInfo {
            device: encoder.device,
            width,
            height,
            chroma: i32::from(yuv444),
        };
        // SAFETY: the device pointer belongs to this live library instance.
        let result = unsafe { (encoder.api.create_encoder)(&info, &mut encoder.handle) };
        if result != 0 || encoder.handle.is_null() {
            encoder.defer_cleanup(context);
            return Err("The PyroWave library could not open the exact encoder configuration");
        }
        Ok(encoder)
    }

    pub(super) fn defer_cleanup(self, context: &ProviderContext) {
        context.defer_cleanup(move || {
            drop(self);
            Ok(())
        });
    }

    pub fn encode_cpu(
        &mut self,
        data: &mut super::input::CpuInput,
        limit: usize,
    ) -> NativeResult<()> {
        let input = data.buffer();
        let rate = RateControl {
            maximum_bitstream_size: limit,
        };
        // SAFETY: CpuInput owns all initialized planes described by the C buffer.
        // The C API copies CPU pixels to its upload buffers before it returns.
        if unsafe { (self.api.encode)(self.handle, &input, &rate) } != 0 {
            return Err("The PyroWave library could not encode the supplied CPU planes");
        }
        Ok(())
    }

    /// Wait for the current submission without borrowing the mapped memory.
    pub(super) fn readback_size(&self) -> NativeResult<usize> {
        let mut raw = ptr::null();
        let mut metadata = ptr::null();
        let mut size = 0;
        let mut metadata_size = 0;
        // SAFETY: this call waits for and sizes the encoder's current bitstream.
        // The returned borrow stays native and is never dereferenced by Rust.
        let result = unsafe {
            (self.api.raw)(
                self.handle,
                &mut raw,
                &mut size,
                &mut metadata,
                &mut metadata_size,
            )
        };
        if result != 0 || raw.is_null() {
            return Err("The PyroWave library could not read back the encoded frame");
        }
        Ok(size)
    }

    pub fn packetize(
        &self,
        boundary: usize,
        readback_size: Option<usize>,
    ) -> NativeResult<(Vec<u8>, Vec<Packet>)> {
        let size = match readback_size {
            Some(size) => size,
            None => self.readback_size()?,
        };
        let capacity = size
            .checked_add(8)
            .filter(|capacity| *capacity <= MAX_FRAME_BYTES)
            .ok_or("The encoded PyroWave frame exceeds the bounded output buffer")?;
        let mut count = 0;
        // SAFETY: this queries the same completed frame for packet descriptors.
        let result = unsafe { (self.api.count)(self.handle, boundary, &mut count) };
        if result != 0 || count == 0 || count > capacity / 8 {
            return Err("The PyroWave frame has an invalid native packet count");
        }
        let mut packets = vec![Packet::default(); count];
        let mut bytes = vec![0; capacity];
        let mut used = 0;
        // SAFETY: packet and payload buffers have the capacities queried above,
        // computed by the same encoder for the same unchanged frame and boundary.
        let result = unsafe {
            (self.api.packetize)(
                self.handle,
                packets.as_mut_ptr(),
                boundary,
                &mut used,
                bytes.as_mut_ptr().cast(),
                bytes.len(),
            )
        };
        if result != 0 || used == 0 || used > count {
            return Err("The PyroWave frame could not be packetized");
        }
        packets.truncate(used);
        if !packets.iter().all(|packet| {
            packet.size != 0 && packet.offset <= capacity && packet.size <= capacity - packet.offset
        }) {
            return Err("The PyroWave library returned an invalid native packet layout");
        }
        Ok((bytes, packets))
    }

    /// A lost device could not prove that it retired outstanding reads. Keep
    /// the corresponding device and library alive along with the pinned input.
    pub fn abandon(&mut self) {
        self.abandoned = true;
    }

    #[cfg(target_os = "linux")]
    fn retire_device(&self, destroy: TryDestroyDevice) -> bool {
        const RETIREMENT_WAIT_MS: u32 = 200;
        // SAFETY: the encoder has released its handle and only this owner
        // accesses the device. A busy result leaves the entire device live.
        let reason = match unsafe { destroy(self.device, RETIREMENT_WAIT_MS) } {
            0 => return true,
            1 => "Another NVIDIA device exceeded the PyroWave cleanup wait",
            _ => "PyroWave could not confirm device retirement",
        };
        CleanupFailure::new(reason).warn(
            &self.logger,
            "PyroWave GPU cleanup could not release its device",
            "The device stays retained while the host continues closing or replacing the provider.",
        );
        false
    }

    #[cfg(target_os = "windows")]
    pub fn retire_handle(&mut self) {
        let handle = std::mem::replace(&mut self.handle, ptr::null_mut());
        if !handle.is_null() {
            // SAFETY: this instance exclusively owns this encoder handle.
            unsafe { (self.api.destroy_encoder)(handle) };
        }
    }
}

impl Drop for Encoder {
    fn drop(&mut self) {
        if self.abandoned {
            return;
        }
        // SAFETY: each handle belongs to this instance. Destroy the encoder
        // before its device, then release the library with the stored Api.
        unsafe {
            if !self.handle.is_null() {
                (self.api.destroy_encoder)(self.handle);
            }
            if !self.device.is_null() {
                #[cfg(target_os = "linux")]
                if let Some(destroy) = self.api.try_destroy_device {
                    if !self.retire_device(destroy) {
                        return;
                    }
                } else {
                    (self.api.destroy_device)(self.device);
                }
                #[cfg(not(target_os = "linux"))]
                (self.api.destroy_device)(self.device);
            }
            ManuallyDrop::drop(&mut self.api);
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
static TEST_ENCODE_CALLS: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);

#[cfg(all(test, target_os = "linux"))]
static TEST_ENCODER_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(all(test, target_os = "linux"))]
static TEST_PACKET: [u8; 16] = [
    0x7f, 0xc0, 0x1f, 0x80, 1, 0, 0, 0, 0x5a, 0x5a, 0x02, 0, 7, 0, 0, 0,
];

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_create_device(out: *mut Handle) -> i32 {
    // SAFETY: the native opener supplies a writable output slot.
    unsafe { *out = ptr::dangling_mut::<u8>().cast() };
    0
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_create_device_by_compat(
    _: u32,
    _: u32,
    _: *const [u8; 16],
    _: *const [u8; 16],
    _: *const [u8; 8],
    _: i32,
    out: *mut Handle,
) -> i32 {
    // SAFETY: the native opener supplies the writable output slot.
    unsafe { test_create_device(out) }
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_destroy_handle(_: Handle) {}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_create_encoder(_: *const EncoderInfo, out: *mut Handle) -> i32 {
    // SAFETY: the native opener supplies a writable output slot.
    unsafe { *out = ptr::dangling_mut::<u8>().cast() };
    0
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_encode(_: Handle, _: *const CpuBuffer, _: *const RateControl) -> i32 {
    TEST_ENCODE_CALLS.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
    0
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_packet_count(_: Handle, _: usize, out: *mut usize) -> i32 {
    // SAFETY: the native caller provides writable count storage.
    unsafe { *out = 1 };
    0
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_raw_bitstream(
    _: Handle,
    data: *mut *const c_void,
    size: *mut usize,
    metadata: *mut *const c_void,
    metadata_size: *mut usize,
) -> i32 {
    // SAFETY: the native caller provides writable output storage and TEST_PACKET
    // remains alive for the duration of packetization.
    unsafe {
        *data = TEST_PACKET.as_ptr().cast();
        *size = TEST_PACKET.len();
        *metadata = ptr::null();
        *metadata_size = 0;
    }
    0
}

#[cfg(all(test, target_os = "linux"))]
unsafe extern "C" fn test_packetize(
    _: Handle,
    packets: *mut Packet,
    _: usize,
    used: *mut usize,
    buffer: *mut c_void,
    capacity: usize,
) -> i32 {
    if capacity < TEST_PACKET.len() {
        return -1;
    }
    // SAFETY: the caller provides a packet slot and an output buffer of at least
    // TEST_PACKET.len() bytes, checked above.
    unsafe {
        ptr::copy_nonoverlapping(TEST_PACKET.as_ptr(), buffer.cast(), TEST_PACKET.len());
        *packets = Packet {
            offset: 0,
            size: TEST_PACKET.len(),
        };
        *used = 1;
    }
    0
}

#[cfg(all(test, target_os = "linux"))]
impl Encoder {
    pub(super) fn fake_test_lock() -> std::sync::MutexGuard<'static, ()> {
        TEST_ENCODER_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    pub(super) fn fake_for_test(context: &ProviderContext) -> Self {
        TEST_ENCODE_CALLS.store(0, std::sync::atomic::Ordering::SeqCst);
        let api = Api {
            library: libloading::os::unix::Library::this().into(),
            create_device: test_create_device,
            create_device_by_compat: test_create_device_by_compat,
            destroy_device: test_destroy_handle,
            try_destroy_device: None,
            create_encoder: test_create_encoder,
            destroy_encoder: test_destroy_handle,
            encode: test_encode,
            count: test_packet_count,
            raw: test_raw_bitstream,
            packetize: test_packetize,
        };
        Self::open_api(api, Adapter::Default, 128, 128, false, context)
            .expect("fake PyroWave API should open a CPU encoder")
    }

    pub(super) fn fake_encode_calls() -> usize {
        TEST_ENCODE_CALLS.load(std::sync::atomic::Ordering::SeqCst)
    }
}

#[cfg(test)]
impl Encoder {
    pub fn decode_for_test(
        &self,
        packets: &[&[u8]],
        output: &mut super::input::CpuInput,
    ) -> NativeResult<()> {
        #[repr(C)]
        struct DecoderInfo {
            device: Handle,
            width: i32,
            height: i32,
            chroma: i32,
            fragment_path: bool,
        }
        type Create = unsafe extern "C" fn(*const DecoderInfo, *mut Handle) -> i32;
        type Push = unsafe extern "C" fn(Handle, *const c_void, usize) -> i32;
        type Ready = unsafe extern "C" fn(Handle, bool) -> bool;
        type Decode = unsafe extern "C" fn(Handle, *const CpuBuffer) -> i32;
        type Destroy = unsafe extern "C" fn(Handle);
        let library = &self.api.library;
        let load = "The native test decoder is unavailable";
        let data = output.buffer();
        let info = DecoderInfo {
            device: self.device,
            width: data.width,
            height: data.height,
            chroma: 0,
            fragment_path: false,
        };
        // SAFETY: all function signatures are from the pinned 1.0 C API and the
        // decoder receives only the complete packets and writable CPU planes.
        unsafe {
            let create = library
                .get::<Create>(b"pyrowave_decoder_create\0")
                .map_err(|_| load)?;
            let push = library
                .get::<Push>(b"pyrowave_decoder_push_packet\0")
                .map_err(|_| load)?;
            let ready = library
                .get::<Ready>(b"pyrowave_decoder_decode_is_ready\0")
                .map_err(|_| load)?;
            let decode = library
                .get::<Decode>(b"pyrowave_decoder_decode_cpu_buffer_synchronous\0")
                .map_err(|_| load)?;
            let destroy = library
                .get::<Destroy>(b"pyrowave_decoder_destroy\0")
                .map_err(|_| load)?;
            let mut handle = ptr::null_mut();
            if create(&info, &mut handle) != 0 || handle.is_null() {
                return Err("The native PyroWave test decoder could not open");
            }
            let result = if packets
                .iter()
                .all(|p| push(handle, p.as_ptr().cast(), p.len()) == 0)
                && ready(handle, false)
                && decode(handle, &data) == 0
            {
                Ok(())
            } else {
                Err("The independent native decoder could not decode the complete frame")
            };
            destroy(handle);
            result
        }
    }
}

#[cfg(all(test, target_os = "linux"))]
mod tests {
    use super::*;
    use std::cell::Cell;
    use vibeshine_sdk::lifecycle::ProviderScope;

    thread_local! {
        static FAIL_DEVICE: Cell<bool> = const { Cell::new(false) };
        static RELEASE_ORDER: Cell<u32> = const { Cell::new(0) };
    }

    unsafe extern "C" fn create_device(out: *mut Handle) -> i32 {
        // SAFETY: open_api provides a writable output slot. The test handles
        // are tokens and the fixture's destructors never dereference them.
        unsafe { *out = ptr::dangling_mut::<u8>().cast() };
        i32::from(FAIL_DEVICE.get())
    }

    unsafe extern "C" fn create_encoder(_: *const EncoderInfo, out: *mut Handle) -> i32 {
        // SAFETY: open_api provides a writable output slot.
        unsafe { *out = ptr::dangling_mut::<u8>().cast() };
        1
    }

    unsafe extern "C" fn destroy_encoder(_: Handle) {
        RELEASE_ORDER.set(RELEASE_ORDER.get() * 10 + 1);
    }

    unsafe extern "C" fn destroy_device(_: Handle) {
        RELEASE_ORDER.set(RELEASE_ORDER.get() * 10 + 2);
    }

    #[test]
    fn startup_errors_precede_retirement_of_partially_created_native_handles() {
        macro_rules! unused_api {
            ($name:ident($($ty:ty),+)) => {
                unsafe extern "C" fn $name($(_: $ty),+) -> i32 { -1 }
            };
        }
        unused_api!(
            compat(u32, u32, *const [u8; 16], *const [u8; 16], *const [u8; 8], i32, *mut Handle)
        );
        unused_api!(encode(Handle, *const CpuBuffer, *const RateControl));
        unused_api!(count(Handle, usize, *mut usize));
        unused_api!(raw(Handle, *mut *const c_void, *mut usize, *mut *const c_void, *mut usize));
        unused_api!(packetize(Handle, *mut Packet, usize, *mut usize, *mut c_void, usize));

        for (fail_device, failure, release_order) in [
            (
                true,
                "The PyroWave library could not open the selected Vulkan device",
                2,
            ),
            (
                false,
                "The PyroWave library could not open the exact encoder configuration",
                12,
            ),
        ] {
            FAIL_DEVICE.set(fail_device);
            RELEASE_ORDER.set(0);
            let api = Api {
                library: libloading::os::unix::Library::this().into(),
                create_device,
                create_device_by_compat: compat,
                destroy_device,
                try_destroy_device: None,
                create_encoder,
                destroy_encoder,
                encode,
                count,
                raw,
                packetize,
            };
            let mut scope = ProviderScope::new(Logger::new(|_| Ok(())));
            let opened =
                Encoder::open_api(api, Adapter::Default, 128, 128, false, &scope.context());
            assert_eq!(opened.err(), Some(failure));
            assert_eq!(RELEASE_ORDER.get(), 0);
            scope.finish();
            assert_eq!(RELEASE_ORDER.get(), release_order);
        }
    }
}
