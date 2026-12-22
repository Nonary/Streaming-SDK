//! CUDA conversion and plane transfer from mapped GPU arrays. The caller owns
//! the array registration and the NVENC input allocation for the full launch.

use super::{Error, Kind, Result};
use libloading::Library;
use std::cell::{Cell, RefCell};
use std::ffi::{c_char, c_int, c_uint, c_void};
use std::mem::{size_of, size_of_val};
use std::ptr::{null, null_mut};
use vibeshine_sdk::encoder::{BitDepth, Chroma, ColorRange, ColorSpace, EncoderConfig};
use vibeshine_sdk::lifecycle::CleanupFailure;
use vibeshine_sdk::logging::Logger;
use vibeshine_sdk::stream::dmabuf::{GammaLut, MAX_GAMMA_LUT_ENTRIES};

type Module = *mut c_void;
type Function = *mut c_void;
type Texture = u64;
type LoadModule = unsafe extern "C" fn(*mut Module, *const c_void) -> c_int;
type UnloadModule = unsafe extern "C" fn(Module) -> c_int;
type GetFunction = unsafe extern "C" fn(*mut Function, Module, *const c_char) -> c_int;
type CreateTexture = unsafe extern "C" fn(
    *mut Texture,
    *const ResourceDesc,
    *const TextureDesc,
    *const c_void,
) -> c_int;
type DestroyTexture = unsafe extern "C" fn(Texture) -> c_int;
type LaunchKernel = unsafe extern "C" fn(
    Function,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    c_uint,
    *mut c_void,
    *mut *mut c_void,
    *mut *mut c_void,
) -> c_int;
type Synchronize = unsafe extern "C" fn() -> c_int;
type Allocate = unsafe extern "C" fn(*mut u64, usize) -> c_int;
type AllocatePitch = unsafe extern "C" fn(*mut u64, *mut usize, usize, usize, u32) -> c_int;
type Upload = unsafe extern "C" fn(u64, *const c_void, usize) -> c_int;
type Free = unsafe extern "C" fn(u64) -> c_int;

const CUDA_RESOURCE_TYPE_ARRAY: u32 = 0;
const CUDA_ADDRESS_MODE_CLAMP: u32 = 1;
const CUDA_FILTER_MODE_POINT: u32 = 0;
const CUDA_FILTER_MODE_LINEAR: u32 = 1;
const CUDA_READ_AS_INTEGER: u32 = 1;
const BLOCK: (u32, u32) = (16, 16);
const PTX: &[u8] = concat!(include_str!("convert.ptx"), "\0").as_bytes();

#[repr(C)]
union Resource {
    array: *mut c_void,
    reserved: [c_int; 32],
}

#[repr(C)]
struct ResourceDesc {
    kind: u32,
    resource: Resource,
    flags: u32,
}

#[derive(Default)]
#[repr(C)]
struct TextureDesc {
    address_mode: [u32; 3],
    filter_mode: u32,
    flags: u32,
    max_anisotropy: u32,
    mipmap_filter: u32,
    mipmap_bias: f32,
    min_mipmap_level: f32,
    max_mipmap_level: f32,
    border: [f32; 4],
    reserved: [c_int; 12],
}

// The pinned CUDA driver definitions are CUDA_RESOURCE_DESC_v1 and
// CUDA_TEXTURE_DESC_v1 for the 64-bit target.
const _: () = {
    assert!(std::mem::size_of::<ResourceDesc>() == 144);
    assert!(std::mem::offset_of!(ResourceDesc, resource) == 8);
    assert!(std::mem::offset_of!(ResourceDesc, flags) == 136);
    assert!(std::mem::size_of::<TextureDesc>() == 104);
};

#[derive(Debug)]
pub(super) enum LaunchFailure {
    Unavailable(Error),
    Unsettled(Error),
}

pub(super) struct Input {
    pub array: *mut c_void,
    pub swizzle_bgr: bool,
    pub width: u32,
    pub height: u32,
}

/// Device-owned RGB10A2 containing BT.2020 PQ. Red occupies the low ten bits.
pub(super) struct PackedInput {
    pub pointer: u64,
    pub pitch: usize,
    pub width: u32,
    pub height: u32,
}

pub(super) struct Output {
    pub pointer: u64,
    pub pitch: usize,
}

pub(super) struct Kernel {
    module: Module,
    texture_function: Function,
    gamma_function: Function,
    neutral_function: Function,
    packed_function: Function,
    p010_transfer: Function,
    unload: UnloadModule,
    create_texture: CreateTexture,
    destroy_texture: DestroyTexture,
    launch: LaunchKernel,
    synchronize: Synchronize,
    allocate: Allocate,
    allocate_pitch: AllocatePitch,
    upload: Upload,
    free: Free,
    gamma: RefCell<GammaCache>,
    neutral: Cell<NeutralSurface>,
    unsettled: Cell<bool>,
    logger: Logger,
}

#[derive(Default)]
struct GammaCache {
    pointer: u64,
    last: Option<GammaLut>,
}

#[derive(Clone, Copy, Default)]
struct DeviceGamma {
    pointer: u64,
    count: u32,
}

#[derive(Clone, Copy, Default)]
struct NeutralSurface {
    pointer: u64,
    pitch: usize,
    width: u32,
    height: u32,
}

#[derive(Clone, Copy)]
struct SourceFormat {
    width: u32,
    height: u32,
    swizzle_bgr: bool,
    sdr_white_nits: f32,
}

#[repr(C)]
struct Conversion {
    width: u32,
    height: u32,
    source_width: u32,
    source_height: u32,
    left: u32,
    top: u32,
    fit_width: u32,
    fit_height: u32,
    swizzle_bgr: u32,
    ten_bit: u32,
    planar: u32,
    sdr_white_nits: f32,
    matrix: [[f32; 4]; 3],
}

const _: () = {
    // Keep this layout in sync with the by-value argument in the bundled PTX.
    assert!(std::mem::size_of::<Conversion>() == 96);
    assert!(std::mem::offset_of!(Conversion, matrix) == 48);
};

impl Conversion {
    fn new(input: SourceFormat, output: &Output, config: &EncoderConfig) -> Result<Self> {
        let width = config.width;
        let height = config.height;
        let planar = config.chroma == Chroma::Yuv444;
        let ten_bit = config.bit_depth == BitDepth::Ten;
        if output.pointer == 0
            || input.width == 0
            || input.height == 0
            || width == 0
            || height == 0
            || output.pitch < width as usize * (if ten_bit { 2 } else { 1 })
            || (ten_bit && (!output.pointer.is_multiple_of(2) || !output.pitch.is_multiple_of(2)))
            || (!planar && (!width.is_multiple_of(2) || !height.is_multiple_of(2)))
        {
            return Err(Error::new(
                Kind::InvalidInput,
                "CUDA conversion requires a source extent and a matching pitched output surface",
            ));
        }

        // Canary truncates the fitted floating-point extent and offset
        // independently when building the luma and chroma GL viewports.
        let scale = (width as f32 / input.width as f32).min(height as f32 / input.height as f32);
        let fitted_width = (input.width as f32 * scale).min(width as f32);
        let fitted_height = (input.height as f32 * scale).min(height as f32);

        let (red, blue) = match config.color.space {
            ColorSpace::Srgb | ColorSpace::Bt709 => (0.2126, 0.0722),
            ColorSpace::Bt601 => (0.299, 0.114),
            ColorSpace::Bt2020 | ColorSpace::Bt2020Pq => (0.2627, 0.0593),
        };
        let green = 1.0 - red - blue;
        let (y_offset, y_span, uv_offset, uv_span) = match (config.color.range, ten_bit) {
            (ColorRange::Limited, false) => (16.0, 219.0, 128.0, 224.0),
            (ColorRange::Limited, true) => (64.0, 876.0, 512.0, 896.0),
            (ColorRange::Full, false) => (0.0, 255.0, 128.0, 255.0),
            (ColorRange::Full, true) => (0.0, 1023.0, 512.0, 1023.0),
        };
        let cb = uv_span / (2.0 * (1.0 - blue));
        let cr = uv_span / (2.0 * (1.0 - red));
        let matrix = if ten_bit && !planar {
            crate::linux_frame::canary_p010_matrix(config.color.space, config.color.range)
        } else {
            [
                [y_span * red, y_span * green, y_span * blue, y_offset],
                [-red * cb, -green * cb, uv_span * 0.5, uv_offset],
                [uv_span * 0.5, -green * cr, -blue * cr, uv_offset],
            ]
        };
        Ok(Self {
            width,
            height,
            source_width: input.width,
            source_height: input.height,
            left: ((width as f32 - fitted_width) / 2.0) as u32,
            top: ((height as f32 - fitted_height) / 2.0) as u32,
            fit_width: fitted_width as u32,
            fit_height: fitted_height as u32,
            swizzle_bgr: u32::from(input.swizzle_bgr),
            ten_bit: u32::from(ten_bit),
            planar: u32::from(planar),
            sdr_white_nits: input.sdr_white_nits,
            matrix,
        })
    }
}

impl Kernel {
    pub(super) fn load(cuda: &Library, logger: &Logger) -> Result<Self> {
        let load: LoadModule = super::symbol(cuda, b"cuModuleLoadData\0")?;
        let unload: UnloadModule = super::symbol(cuda, b"cuModuleUnload\0")?;
        let find: GetFunction = super::symbol(cuda, b"cuModuleGetFunction\0")?;
        let create_texture = super::symbol(cuda, b"cuTexObjectCreate\0")?;
        let destroy_texture = super::symbol(cuda, b"cuTexObjectDestroy\0")?;
        let launch = super::symbol(cuda, b"cuLaunchKernel\0")?;
        let synchronize = super::symbol(cuda, b"cuCtxSynchronize\0")?;
        let allocate = super::symbol(cuda, b"cuMemAlloc_v2\0")?;
        let allocate_pitch = super::symbol(cuda, b"cuMemAllocPitch_v2\0")?;
        let upload = super::symbol(cuda, b"cuMemcpyHtoD_v2\0")?;
        let free = super::symbol(cuda, b"cuMemFree_v2\0")?;
        let mut kernel = Self {
            module: null_mut(),
            texture_function: null_mut(),
            gamma_function: null_mut(),
            neutral_function: null_mut(),
            packed_function: null_mut(),
            p010_transfer: null_mut(),
            unload,
            create_texture,
            destroy_texture,
            launch,
            synchronize,
            allocate,
            allocate_pitch,
            upload,
            free,
            gamma: RefCell::default(),
            neutral: Cell::default(),
            unsettled: Cell::new(false),
            logger: logger.clone(),
        };
        // SAFETY: a live CUDA context is current on this worker, the library
        // outlives this handle, and PTX is a static NUL-terminated data string.
        status(
            unsafe { load(&mut kernel.module, PTX.as_ptr().cast()) },
            "CUDA could not load the encoder color conversion kernel",
        )?;
        for (function, name) in [
            (&mut kernel.texture_function, c"vibeshine_rgb_to_yuv"),
            (
                &mut kernel.gamma_function,
                c"vibeshine_calibrated_rgb_to_yuv",
            ),
            (&mut kernel.neutral_function, c"vibeshine_sdr_to_pq"),
            (&mut kernel.packed_function, c"vibeshine_rgb10_pq_to_yuv"),
            (&mut kernel.p010_transfer, c"vibeshine_transfer_p010"),
        ] {
            // SAFETY: the just-loaded module owns both named functions.
            let result = unsafe { find(function, kernel.module, name.as_ptr()) };
            status(
                result,
                "CUDA could not find the encoder color conversion kernel",
            )?;
        }
        Ok(kernel)
    }

    /// Transfer the mapped R16 and RG16 output planes into the encoder's
    /// pitched P010 surface. Keep both CUDA arrays and the destination alive
    /// until the transfer settles, including when quarantine owns retirement.
    pub(super) fn transfer_p010(
        &self,
        planes: [*mut c_void; 2],
        output: Output,
        extent: [u32; 2],
    ) -> std::result::Result<(), LaunchFailure> {
        self.ensure_usable()?;
        let [width, height] = extent;
        if planes.iter().any(|array| array.is_null())
            || width == 0
            || height == 0
            || !width.is_multiple_of(2)
            || !height.is_multiple_of(2)
            || output.pointer == 0
            || !output.pointer.is_multiple_of(2)
            || !output.pitch.is_multiple_of(2)
            || output.pitch < width as usize * 2
        {
            return Err(LaunchFailure::Unavailable(Error::new(
                Kind::InvalidInput,
                "CUDA P010 transfer requires two mapped planes and an aligned pitched surface",
            )));
        }

        let descriptor = TextureDesc {
            address_mode: [CUDA_ADDRESS_MODE_CLAMP; 3],
            filter_mode: CUDA_FILTER_MODE_POINT,
            flags: CUDA_READ_AS_INTEGER,
            ..TextureDesc::default()
        };
        let source_error = "CUDA could not read a mapped OpenGL P010 plane";
        let y = self.create_array_texture(planes[0], &descriptor, source_error)?;
        let uv = match self.create_array_texture(planes[1], &descriptor, source_error) {
            Ok(texture) => texture,
            Err(error) => {
                self.release_texture(y);
                return Err(error);
            }
        };
        let mut arguments = [
            (&raw const y).cast_mut().cast(),
            (&raw const uv).cast_mut().cast(),
            (&raw const output.pointer).cast_mut().cast(),
            (&raw const output.pitch).cast_mut().cast(),
            (&raw const width).cast_mut().cast(),
            (&raw const height).cast_mut().cast(),
        ];
        let submitted = self.enqueue(self.p010_transfer, (width / 2, height / 2), &mut arguments);
        let result = self.finish(submitted, "CUDA could not launch the P010 plane transfer");
        if !matches!(result, Err(LaunchFailure::Unsettled(_))) {
            self.release_texture(uv);
            self.release_texture(y);
        }
        result
    }

    /// The caller keeps the source array and destination CUDA allocation on
    /// the current context until this returns a settled result.
    pub(super) fn launch(
        &self,
        input: Input,
        output: Output,
        config: &EncoderConfig,
    ) -> std::result::Result<(), LaunchFailure> {
        self.launch_texture(input, output, config, 0.0, None)
    }

    pub(super) fn launch_with_gamma(
        &self,
        input: Input,
        output: Output,
        config: &EncoderConfig,
        gamma: Option<&GammaLut>,
    ) -> std::result::Result<(), LaunchFailure> {
        match gamma {
            Some(lut) => self.launch_texture(input, output, config, 0.0, Some(lut)),
            None => self.launch(input, output, config),
        }
    }

    /// Preserve the negotiated PQ format while the HDR effect is unavailable or off.
    pub(super) fn launch_neutral_sdr_to_pq(
        &self,
        input: Input,
        output: Output,
        config: &EncoderConfig,
        sdr_brightness: i16,
    ) -> std::result::Result<(), LaunchFailure> {
        self.launch_texture(
            input,
            output,
            config,
            white_nits(config, sdr_brightness)?,
            None,
        )
    }

    pub(super) fn launch_neutral_sdr_to_pq_with_gamma(
        &self,
        input: Input,
        output: Output,
        config: &EncoderConfig,
        sdr_brightness: i16,
        gamma: Option<&GammaLut>,
    ) -> std::result::Result<(), LaunchFailure> {
        match gamma {
            Some(lut) => self.launch_texture(
                input,
                output,
                config,
                white_nits(config, sdr_brightness)?,
                Some(lut),
            ),
            None => self.launch_neutral_sdr_to_pq(input, output, config, sdr_brightness),
        }
    }

    /// The effect owns the pitched PQ allocation until CUDA confirms completion.
    pub(super) fn launch_packed_pq(
        &self,
        input: PackedInput,
        output: Output,
        config: &EncoderConfig,
    ) -> std::result::Result<(), LaunchFailure> {
        self.ensure_usable()?;
        require_pq(config)?;
        if input.pointer == 0
            || !input.pointer.is_multiple_of(4)
            || !input.pitch.is_multiple_of(4)
            || input.pitch < input.width as usize * 4
        {
            return Err(LaunchFailure::Unavailable(Error::new(
                Kind::InvalidInput,
                "The RGB10A2 PQ source requires an aligned, pitched CUDA allocation",
            )));
        }
        let parameters = Conversion::new(
            SourceFormat {
                width: input.width,
                height: input.height,
                swizzle_bgr: false,
                sdr_white_nits: 0.0,
            },
            &output,
            config,
        )
        .map_err(LaunchFailure::Unavailable)?;
        let mut arguments = [
            (&raw const input.pointer).cast_mut().cast(),
            (&raw const input.pitch).cast_mut().cast(),
            (&raw const output.pointer).cast_mut().cast(),
            (&raw const output.pitch).cast_mut().cast(),
            (&raw const parameters).cast_mut().cast(),
        ];
        self.run(self.packed_function, &parameters, &mut arguments)
    }

    fn launch_texture(
        &self,
        input: Input,
        output: Output,
        config: &EncoderConfig,
        sdr_white_nits: f32,
        gamma: Option<&GammaLut>,
    ) -> std::result::Result<(), LaunchFailure> {
        self.ensure_usable()?;
        if input.array.is_null() {
            return Err(LaunchFailure::Unavailable(Error::new(
                Kind::InvalidInput,
                "CUDA RGB conversion requires a live source array",
            )));
        }
        let parameters = Conversion::new(
            SourceFormat {
                width: input.width,
                height: input.height,
                swizzle_bgr: input.swizzle_bgr,
                sdr_white_nits,
            },
            &output,
            config,
        )
        .map_err(LaunchFailure::Unavailable)?;
        let gamma = self.prepare_gamma(gamma)?;
        let neutral = if sdr_white_nits == 0.0 {
            None
        } else {
            Some(self.prepare_neutral(input.width, input.height)?)
        };
        let descriptor = TextureDesc {
            address_mode: [CUDA_ADDRESS_MODE_CLAMP; 3],
            filter_mode: CUDA_FILTER_MODE_LINEAR,
            ..TextureDesc::default()
        };
        let texture = self.create_array_texture(
            input.array,
            &descriptor,
            "CUDA could not sample the imported RGB surface",
        )?;

        let mut arguments = [
            (&raw const texture).cast_mut().cast(),
            (&raw const output.pointer).cast_mut().cast(),
            (&raw const output.pitch).cast_mut().cast(),
            (&raw const parameters).cast_mut().cast(),
            (&raw const gamma.pointer).cast_mut().cast(),
            (&raw const gamma.count).cast_mut().cast(),
        ];
        let result = match neutral {
            Some(scratch) => self.run_neutral(texture, scratch, output, gamma, &parameters),
            None if gamma.count != 0 => self.run(self.gamma_function, &parameters, &mut arguments),
            None => self.run(self.texture_function, &parameters, &mut arguments[..4]),
        };
        if !matches!(result, Err(LaunchFailure::Unsettled(_))) {
            self.release_texture(texture);
        }
        result
    }

    fn create_array_texture(
        &self,
        array: *mut c_void,
        descriptor: &TextureDesc,
        reason: &'static str,
    ) -> std::result::Result<Texture, LaunchFailure> {
        let mut resource = ResourceDesc {
            kind: CUDA_RESOURCE_TYPE_ARRAY,
            resource: Resource { reserved: [0; 32] },
            flags: 0,
        };
        resource.resource.array = array;
        let mut texture = 0;
        // SAFETY: The descriptor matches the driver ABI and the caller holds
        // the mapped array until all kernel reads using this texture settle.
        status(
            unsafe { (self.create_texture)(&mut texture, &resource, descriptor, null()) },
            reason,
        )
        .map_err(LaunchFailure::Unavailable)?;
        if texture == 0 {
            return Err(LaunchFailure::Unavailable(Error::new(
                Kind::Unavailable,
                "CUDA returned an empty texture for a mapped array",
            )));
        }
        Ok(texture)
    }

    fn release_texture(&self, texture: Texture) {
        // SAFETY: The caller invokes this only when no kernel can read the texture.
        if unsafe { (self.destroy_texture)(texture) } != 0 {
            self.warn_release("CUDA could not destroy the converted frame's texture object");
        }
    }

    fn prepare_gamma(
        &self,
        lut: Option<&GammaLut>,
    ) -> std::result::Result<DeviceGamma, LaunchFailure> {
        let Some(lut) = lut else {
            return Ok(DeviceGamma::default());
        };
        let entries = lut.entries();
        let mut cache = self.gamma.borrow_mut();
        if cache.pointer == 0 {
            // SAFETY: CUDA allocates this bounded table on the current context.
            let result = unsafe {
                (self.allocate)(
                    &mut cache.pointer,
                    MAX_GAMMA_LUT_ENTRIES * size_of::<[u16; 3]>(),
                )
            };
            status(result, "CUDA could not allocate the display gamma table")
                .map_err(LaunchFailure::Unavailable)?;
        }
        if !cache
            .last
            .as_ref()
            .is_some_and(|last| std::ptr::eq(last.entries(), entries) || last.entries() == entries)
        {
            cache.last = None;
            // SAFETY: the SDK bounds the immutable slice of contiguous RGB16
            // triples to the allocated table size. Retain it through the fence.
            let result = unsafe {
                (self.upload)(cache.pointer, entries.as_ptr().cast(), size_of_val(entries))
            };
            self.finish(result, "CUDA could not upload the display gamma table")?;
            cache.last = Some(lut.clone());
        }
        Ok(DeviceGamma {
            pointer: cache.pointer,
            count: entries.len() as u32,
        })
    }

    fn prepare_neutral(
        &self,
        width: u32,
        height: u32,
    ) -> std::result::Result<NeutralSurface, LaunchFailure> {
        let existing = self.neutral.get();
        if existing.width >= width && existing.height >= height {
            return Ok(existing);
        }
        let mut surface = NeutralSurface {
            width,
            height,
            ..NeutralSurface::default()
        };
        // SAFETY: the pitched RGB10 texture is allocated on the same CUDA context.
        let allocated = unsafe {
            (self.allocate_pitch)(
                &mut surface.pointer,
                &mut surface.pitch,
                width as usize * 4,
                height as usize,
                16,
            )
        };
        status(
            allocated,
            "CUDA could not allocate the neutral PQ conversion surface",
        )
        .map_err(LaunchFailure::Unavailable)?;
        self.neutral.set(surface);
        self.release_allocation(
            existing.pointer,
            "CUDA could not release the previous neutral PQ surface",
        );
        Ok(surface)
    }

    fn run_neutral(
        &self,
        texture: Texture,
        scratch: NeutralSurface,
        output: Output,
        gamma: DeviceGamma,
        parameters: &Conversion,
    ) -> std::result::Result<(), LaunchFailure> {
        let mut prepare = [
            (&raw const texture).cast_mut().cast(),
            (&raw const scratch.pointer).cast_mut().cast(),
            (&raw const scratch.pitch).cast_mut().cast(),
            std::ptr::from_ref(parameters).cast_mut().cast(),
            (&raw const gamma.pointer).cast_mut().cast(),
            (&raw const gamma.count).cast_mut().cast(),
        ];
        let submitted = self.enqueue(
            self.neutral_function,
            (parameters.source_width, parameters.source_height),
            &mut prepare,
        );
        if submitted != 0 {
            return self.finish(
                submitted,
                "CUDA could not launch the neutral PQ preprocessing kernel",
            );
        }
        // The encoder kernel reads the pitched RGB10A2 surface on the same
        // stream. This fence covers both kernels and the original texture.
        let mut encode = [
            (&raw const scratch.pointer).cast_mut().cast(),
            (&raw const scratch.pitch).cast_mut().cast(),
            (&raw const output.pointer).cast_mut().cast(),
            (&raw const output.pitch).cast_mut().cast(),
            std::ptr::from_ref(parameters).cast_mut().cast(),
        ];
        self.run(self.packed_function, parameters, &mut encode)
    }

    fn ensure_usable(&self) -> std::result::Result<(), LaunchFailure> {
        if self.unsettled.get() {
            Err(LaunchFailure::Unsettled(Error::new(
                Kind::Interrupted,
                "CUDA conversion cannot reuse a context with unsettled work",
            )))
        } else {
            Ok(())
        }
    }

    fn run(
        &self,
        function: Function,
        parameters: &Conversion,
        arguments: &mut [*mut c_void],
    ) -> std::result::Result<(), LaunchFailure> {
        let factor = if parameters.planar != 0 { 1 } else { 2 };
        let submitted = self.enqueue(
            function,
            (parameters.width / factor, parameters.height / factor),
            arguments,
        );
        self.finish(
            submitted,
            "CUDA could not launch the encoder color conversion kernel",
        )
    }

    fn enqueue(
        &self,
        function: Function,
        dimensions: (u32, u32),
        arguments: &mut [*mut c_void],
    ) -> c_int {
        // SAFETY: arguments match the checked-in kernel signature and the
        // caller owns its source and output allocations. Kernel launch
        // copies the argument values before returning.
        unsafe {
            (self.launch)(
                function,
                dimensions.0.div_ceil(BLOCK.0),
                dimensions.1.div_ceil(BLOCK.1),
                1,
                BLOCK.0,
                BLOCK.1,
                1,
                0,
                null_mut(),
                arguments.as_mut_ptr(),
                null_mut(),
            )
        }
    }

    fn finish(
        &self,
        submitted: c_int,
        reason: &'static str,
    ) -> std::result::Result<(), LaunchFailure> {
        // Synchronize even after a failed launch. A CUDA API failure can also
        // report prior asynchronous work. Leave the texture and module alive
        // if CUDA cannot tell us that all reads have ended.
        let completion = unsafe { (self.synchronize)() };
        if completion != 0 {
            self.unsettled.set(true);
            return Err(LaunchFailure::Unsettled(Error::new(
                Kind::Interrupted,
                format!(
                    "CUDA could not confirm completion of color-conversion work (status {completion})"
                ),
            )));
        }
        status(submitted, reason).map_err(LaunchFailure::Unavailable)
    }

    fn release_allocation(&self, pointer: u64, reason: &'static str) {
        // SAFETY: the context owns the allocation and no CUDA work can read it.
        if pointer != 0 && unsafe { (self.free)(pointer) } != 0 {
            self.warn_release(reason);
        }
    }

    fn warn_release(&self, reason: &str) {
        CleanupFailure::new(reason).warn(
            &self.logger,
            "Could not release a CUDA conversion resource",
            "The provider continues retiring its own resources.",
        );
    }
}

fn white_nits(config: &EncoderConfig, brightness: i16) -> std::result::Result<f32, LaunchFailure> {
    require_pq(config)?;
    if (0..=100).contains(&brightness) {
        Ok(f32::from(100 + brightness))
    } else {
        Err(LaunchFailure::Unavailable(Error::new(
            Kind::InvalidInput,
            "Neutral SDR-to-PQ conversion requires SDR brightness between 0 and 100",
        )))
    }
}

fn require_pq(config: &EncoderConfig) -> std::result::Result<(), LaunchFailure> {
    if config.bit_depth == BitDepth::Ten && config.color.space == ColorSpace::Bt2020Pq {
        Ok(())
    } else {
        Err(LaunchFailure::Unavailable(Error::new(
            Kind::Unsupported,
            "The CUDA HDR conversion requires negotiated ten-bit BT.2020 PQ output",
        )))
    }
}

impl Drop for Kernel {
    fn drop(&mut self) {
        if !self.module.is_null() && !self.unsettled.get() {
            let gamma = self.gamma.get_mut().pointer;
            self.release_allocation(gamma, "CUDA could not free the display gamma table");
            self.release_allocation(
                self.neutral.get().pointer,
                "CUDA could not free the neutral PQ conversion surface",
            );
            // SAFETY: the provider keeps the CUDA context and driver live
            // until after this kernel is retired.
            let status = unsafe { (self.unload)(self.module) };
            if status != 0 {
                self.warn_release("CUDA could not unload the color conversion module");
            }
        }
    }
}

fn status(result: c_int, reason: &'static str) -> Result<()> {
    if result == 0 {
        Ok(())
    } else {
        Err(Error::new(
            Kind::Unavailable,
            format!("{reason} (status {result})"),
        ))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use vibeshine_sdk::encoder::{Codec, FrameKind, FrameRate, PixelFormat};

    fn config() -> EncoderConfig {
        let mut config = EncoderConfig::new(
            Codec::H264,
            2,
            2,
            FrameRate {
                numerator: 60,
                denominator: 1,
            },
            1_000_000,
            FrameKind::Cpu(PixelFormat::Nv12),
        );
        config.color.space = ColorSpace::Bt709;
        config.color.range = ColorRange::Limited;
        config
    }

    #[test]
    fn conversion_fits_the_source_and_uses_negotiated_code_ranges() {
        let mut config = config();
        config.width = 1920;
        config.height = 1080;
        let input = SourceFormat {
            width: 720,
            height: 1280,
            swizzle_bgr: true,
            sdr_white_nits: 0.0,
        };
        let output = Output {
            pointer: 2,
            pitch: 4096,
        };
        let args = Conversion::new(input, &output, &config).unwrap();
        assert_eq!(
            (args.left, args.top, args.fit_width, args.fit_height),
            (656, 0, 607, 1080)
        );
        assert_eq!(args.swizzle_bgr, 1);
        let black = |row: [f32; 4]| row[3];
        let white = |row: [f32; 4]| row.into_iter().sum::<f32>().round();
        assert_eq!(args.matrix.map(black), [16.0, 128.0, 128.0]);
        assert_eq!(args.matrix.map(white), [235.0, 128.0, 128.0]);

        config.bit_depth = BitDepth::Ten;
        config.chroma = Chroma::Yuv444;
        config.color.space = ColorSpace::Bt2020Pq;
        let args = Conversion::new(input, &output, &config).unwrap();
        assert_eq!((args.ten_bit, args.planar), (1, 1));
        assert_eq!(args.matrix.map(black), [64.0, 512.0, 512.0]);
        assert_eq!(args.matrix.map(white), [940.0, 512.0, 512.0]);
    }

    #[test]
    #[cfg(feature = "native-nvenc")]
    #[ignore = "requires the NVIDIA CUDA driver and an adapter"]
    fn cuda_array_conversion_uses_the_correct_channel_order_and_sample_layout() {
        use super::super::symbol;
        use super::super::{CU_MEMORYTYPE_DEVICE, CU_MEMORYTYPE_HOST, Copy2d};
        use std::mem::zeroed;
        use vibeshine_sdk::stream::dmabuf::GammaLutSource;

        #[repr(C)]
        struct ArrayDesc {
            width: usize,
            height: usize,
            format: u32,
            channels: u32,
        }
        type ArrayCreate = unsafe extern "C" fn(*mut *mut c_void, *const ArrayDesc) -> c_int;
        type ArrayDestroy = unsafe extern "C" fn(*mut c_void) -> c_int;
        type Allocate = unsafe extern "C" fn(*mut u64, *mut usize, usize, usize, u32) -> c_int;
        type Free = unsafe extern "C" fn(u64) -> c_int;
        type Copy = unsafe extern "C" fn(*const Copy2d) -> c_int;
        const CU_MEMORYTYPE_ARRAY: u32 = 3;

        let logger = Logger::stderr("vibeshine.cuda-test");
        let device = crate::nvenc::platform::Device::open(&config(), &logger).unwrap();
        let cuda = device.driver_for_test();
        let create_array: ArrayCreate = symbol(cuda, b"cuArrayCreate_v2\0").unwrap();
        let destroy_array: ArrayDestroy = symbol(cuda, b"cuArrayDestroy\0").unwrap();
        let allocate: Allocate = symbol(cuda, b"cuMemAllocPitch_v2\0").unwrap();
        let free: Free = symbol(cuda, b"cuMemFree_v2\0").unwrap();
        let copy: Copy = symbol(cuda, b"cuMemcpy2D_v2\0").unwrap();

        let kernel = Kernel::load(cuda, &logger).unwrap();
        let mut array = null_mut();
        let mut output = 0;
        let mut pitch = 0;
        let mut nv12 = [0u8; 6];
        let mut bytes = [0; 12];
        let mut planar = [0; 24];
        let mut pq_frames = [[0u8; 12]; 3];
        let p010 = |[lo, hi]: [u8; 2]| {
            let word = u16::from_le_bytes([lo, hi]);
            assert_eq!(word & 63, 0, "P010 padding must be zero");
            word >> 6
        };
        // SAFETY: the live CUDA context owns an ordinary 2x2 CUDA array and
        // the pitched destination, with no other submits on this worker.
        unsafe {
            assert_eq!(
                create_array(
                    &mut array,
                    &ArrayDesc {
                        width: 2,
                        height: 2,
                        format: 1,
                        channels: 4,
                    }
                ),
                0
            );
            assert_eq!(allocate(&mut output, &mut pitch, 8, 6, 16), 0);
            let pixels = [[0u8, 0, 255, 255]; 4];
            assert_eq!(
                copy(&Copy2d {
                    src_type: CU_MEMORYTYPE_HOST,
                    src_host: pixels.as_ptr().cast(),
                    src_pitch: 8,
                    dst_type: CU_MEMORYTYPE_ARRAY,
                    dst_array: array,
                    width_in_bytes: 8,
                    height: 2,
                    ..zeroed()
                }),
                0
            );

            kernel
                .launch(
                    Input {
                        array,
                        swizzle_bgr: true,
                        width: 2,
                        height: 2,
                    },
                    Output {
                        pointer: output,
                        pitch,
                    },
                    &config(),
                )
                .unwrap();
            assert_eq!(
                copy(&Copy2d {
                    src_type: CU_MEMORYTYPE_DEVICE,
                    src_device: output,
                    src_pitch: pitch,
                    dst_type: CU_MEMORYTYPE_HOST,
                    dst_host: nv12.as_mut_ptr().cast(),
                    dst_pitch: 2,
                    width_in_bytes: 2,
                    height: 3,
                    ..zeroed()
                }),
                0
            );
            let mut main10 = config();
            main10.bit_depth = BitDepth::Ten;
            kernel
                .launch(
                    Input {
                        array,
                        swizzle_bgr: true,
                        width: 2,
                        height: 2,
                    },
                    Output {
                        pointer: output,
                        pitch,
                    },
                    &main10,
                )
                .unwrap();
            assert_eq!(
                copy(&Copy2d {
                    src_type: CU_MEMORYTYPE_DEVICE,
                    src_device: output,
                    src_pitch: pitch,
                    dst_type: CU_MEMORYTYPE_HOST,
                    dst_host: bytes.as_mut_ptr().cast(),
                    dst_pitch: 4,
                    width_in_bytes: 4,
                    height: 3,
                    ..zeroed()
                }),
                0
            );
            main10.chroma = Chroma::Yuv444;
            kernel
                .launch(
                    Input {
                        array,
                        swizzle_bgr: true,
                        width: 2,
                        height: 2,
                    },
                    Output {
                        pointer: output,
                        pitch,
                    },
                    &main10,
                )
                .unwrap();
            assert_eq!(
                copy(&Copy2d {
                    src_type: CU_MEMORYTYPE_DEVICE,
                    src_device: output,
                    src_pitch: pitch,
                    dst_type: CU_MEMORYTYPE_HOST,
                    dst_host: planar.as_mut_ptr().cast(),
                    dst_pitch: 4,
                    width_in_bytes: 4,
                    height: 6,
                    ..zeroed()
                }),
                0
            );

            main10.chroma = Chroma::Yuv420;
            main10.color.space = ColorSpace::Bt2020Pq;
            let read_pq = |target: &mut [u8; 12]| {
                assert_eq!(
                    copy(&Copy2d {
                        src_type: CU_MEMORYTYPE_DEVICE,
                        src_device: output,
                        src_pitch: pitch,
                        dst_type: CU_MEMORYTYPE_HOST,
                        dst_host: target.as_mut_ptr().cast(),
                        dst_pitch: 4,
                        width_in_bytes: 4,
                        height: 3,
                        ..zeroed()
                    }),
                    0
                );
            };
            for (brightness, target) in [0, 100].into_iter().zip(&mut pq_frames[..2]) {
                kernel
                    .launch_neutral_sdr_to_pq(
                        Input {
                            array,
                            swizzle_bgr: true,
                            width: 2,
                            height: 2,
                        },
                        Output {
                            pointer: output,
                            pitch,
                        },
                        &main10,
                        brightness,
                    )
                    .unwrap();
                read_pq(target);
            }

            let mut rgb10 = 0;
            let mut rgb10_pitch = 0;
            assert_eq!(allocate(&mut rgb10, &mut rgb10_pitch, 8, 2, 16), 0);
            let packed = [800u32 | (200u32 << 10) | (100u32 << 20); 4];
            assert_eq!(
                copy(&Copy2d {
                    src_type: CU_MEMORYTYPE_HOST,
                    src_host: packed.as_ptr().cast(),
                    src_pitch: 8,
                    dst_type: CU_MEMORYTYPE_DEVICE,
                    dst_device: rgb10,
                    dst_pitch: rgb10_pitch,
                    width_in_bytes: 8,
                    height: 2,
                    ..zeroed()
                }),
                0
            );
            kernel
                .launch_packed_pq(
                    PackedInput {
                        pointer: rgb10,
                        pitch: rgb10_pitch,
                        width: 2,
                        height: 2,
                    },
                    Output {
                        pointer: output,
                        pitch,
                    },
                    &main10,
                )
                .unwrap();
            read_pq(&mut pq_frames[2]);
            assert_eq!(free(rgb10), 0);

            let upload_rgb = |pixels: [[u8; 4]; 4]| {
                assert_eq!(
                    copy(&Copy2d {
                        src_type: CU_MEMORYTYPE_HOST,
                        src_host: pixels.as_ptr().cast(),
                        src_pitch: 8,
                        dst_type: CU_MEMORYTYPE_ARRAY,
                        dst_array: array,
                        width_in_bytes: 8,
                        height: 2,
                        ..zeroed()
                    }),
                    0
                );
            };
            let read_rows = |bytes: &mut [u8], row_bytes: usize, rows: usize| {
                assert_eq!(bytes.len(), row_bytes * rows);
                assert_eq!(
                    copy(&Copy2d {
                        src_type: CU_MEMORYTYPE_DEVICE,
                        src_device: output,
                        src_pitch: pitch,
                        dst_type: CU_MEMORYTYPE_HOST,
                        dst_host: bytes.as_mut_ptr().cast(),
                        dst_pitch: row_bytes,
                        width_in_bytes: row_bytes,
                        height: rows,
                        ..zeroed()
                    }),
                    0
                );
            };
            let input = || Input {
                array,
                swizzle_bgr: true,
                width: 2,
                height: 2,
            };
            let surface = || Output {
                pointer: output,
                pitch,
            };

            let mut planes = [null_mut(); 2];
            let luma = [0x0017_u16, 0xeabb, 0x631c, 0xfffe];
            let chroma = [0x7fff_u16, 0x1401];
            for (plane, (data, width, height, channels)) in planes
                .iter_mut()
                .zip([(&luma[..], 2, 2, 1), (&chroma[..], 1, 1, 2)])
            {
                assert_eq!(
                    create_array(
                        plane,
                        &ArrayDesc {
                            width,
                            height,
                            format: 2, // CU_AD_FORMAT_UNSIGNED_INT16
                            channels,
                        },
                    ),
                    0,
                );
                assert_eq!(
                    copy(&Copy2d {
                        src_type: CU_MEMORYTYPE_HOST,
                        src_host: data.as_ptr().cast(),
                        src_pitch: 4,
                        dst_type: CU_MEMORYTYPE_ARRAY,
                        dst_array: *plane,
                        width_in_bytes: 4,
                        height,
                        ..zeroed()
                    }),
                    0,
                );
            }
            kernel.transfer_p010(planes, surface(), [2, 2]).unwrap();
            let mut transferred = [0u8; 12];
            read_pq(&mut transferred);
            let samples = std::array::from_fn(|index| {
                u16::from_le_bytes([transferred[index * 2], transferred[index * 2 + 1]])
            });
            assert_eq!(samples, [0, 0xea80, 0x6300, 0xffc0, 0x7fc0, 0x1400]);
            for plane in planes {
                assert_eq!(destroy_array(plane), 0);
            }

            let source = GammaLutSource {
                drm_card: 0,
                crtc_id: 1,
                blob_id: 1,
            };
            let nonlinear = GammaLut::new(source, vec![[0; 3], [4096; 3], [65535; 3]]).unwrap();
            let white = GammaLut::new(source, vec![[65535; 3]; 3]).unwrap();
            let black = [0, 0, 0, 255];
            let gray = [255; 4];
            upload_rgb([black, gray, black, gray]);
            let mut sdr = config();
            sdr.width = 4;
            sdr.height = 4;
            let mut row = [0; 4];
            for (lut, expected) in [
                (Some(&nonlinear), [16, 23, 132, 235]),
                (Some(&white), [235; 4]),
                (None, [16, 71, 180, 235]),
            ] {
                kernel
                    .launch_with_gamma(input(), surface(), &sdr, lut)
                    .unwrap();
                read_rows(&mut row, 4, 1);
                assert_eq!(row, expected);
            }

            // Chroma has its own half-viewport and depends on two filtered
            // samples along a single row. The horizontal borders use raw
            // cleared Y=0 and center chroma even under a nonlinear LUT.
            let red = [0, 0, 255, 255];
            upload_rgb([red, red, black, black]);
            sdr.width = 8;
            kernel
                .launch_with_gamma(input(), surface(), &sdr, Some(&nonlinear))
                .unwrap();
            let mut geometry = [0; 48];
            read_rows(&mut geometry, 8, 6);
            assert_eq!(geometry[..8], [0, 0, 63, 63, 63, 63, 0, 0]);
            assert_eq!(geometry[32..40], [128, 128, 102, 240, 102, 240, 128, 128]);
            assert_eq!(geometry[40..], [128; 8]);

            // These two swatches and the UV clear straddle different R16/RG16
            // boundaries than directly rounding the nominal 10-bit code.
            sdr.width = 4;
            sdr.height = 2;
            sdr.bit_depth = BitDepth::Ten;
            for (range, pixel, expected) in [
                (ColorRange::Limited, [0, 0, 31, 255], [86, 500, 567]),
                (ColorRange::Full, [198, 198, 198, 255], [795, 512, 512]),
            ] {
                sdr.color.range = range;
                upload_rgb([pixel; 4]);
                kernel.launch(input(), surface(), &sdr).unwrap();
                let mut picture = [0; 24];
                read_rows(&mut picture, 8, 3);
                let words = picture.as_chunks::<2>().0;
                let [y, cb, cr] = expected;
                assert_eq!(
                    std::array::from_fn::<_, 12, _>(|i| p010(words[i])),
                    [0, y, y, 0, 0, y, y, 0, cb, cr, 511, 511],
                );
            }

            // For neutral HDR, map the original black/white texels into
            // RGB10A2 PQ first and resize the packed PQ codes after that.
            upload_rgb([black, gray, black, gray]);
            main10.width = 4;
            main10.height = 4;
            kernel
                .launch_neutral_sdr_to_pq_with_gamma(
                    input(),
                    surface(),
                    &main10,
                    0,
                    Some(&nonlinear),
                )
                .unwrap();
            let mut neutral = [0; 8];
            read_rows(&mut neutral, 8, 1);
            let neutral =
                std::array::from_fn(|index| p010([neutral[index * 2], neutral[index * 2 + 1]]));
            assert_eq!(neutral, [64, 175, 398, 509]);

            upload_rgb([[128, 128, 128, 255]; 4]);
            main10.width = 2;
            main10.height = 2;
            kernel
                .launch_neutral_sdr_to_pq(input(), surface(), &main10, 0)
                .unwrap();
            let mut gray = [0; 12];
            read_pq(&mut gray);
            assert_eq!(
                std::array::from_fn::<_, 6, _>(|i| p010(gray.as_chunks::<2>().0[i])),
                [382, 382, 382, 382, 512, 512]
            );

            assert_eq!(destroy_array(array), 0);
            assert_eq!(free(output), 0);
        }
        assert_eq!(nv12, [63, 63, 63, 63, 102, 240]);
        let samples = std::array::from_fn(|index| p010([bytes[index * 2], bytes[index * 2 + 1]]));
        assert_eq!(samples, [250, 250, 250, 250, 409, 960]);
        let samples = std::array::from_fn(|index| {
            u16::from_le_bytes([planar[index * 2], planar[index * 2 + 1]]) >> 6
        });
        assert_eq!(
            samples,
            [250, 250, 250, 250, 409, 409, 409, 409, 960, 960, 960, 960]
        );
        let pq_samples = pq_frames.map(|frame| {
            std::array::from_fn(|index| p010([frame[index * 2], frame[index * 2 + 1]]))
        });
        assert_eq!(
            pq_samples,
            [
                [341, 341, 341, 341, 446, 601],
                [391, 391, 391, 391, 439, 608],
                [365, 365, 365, 365, 395, 779],
            ]
        );
    }
}
