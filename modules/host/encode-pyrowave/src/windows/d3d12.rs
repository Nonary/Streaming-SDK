//! Same-adapter D3D12 conversion of an owned DXGI snapshot. The three shared
//! planes remain GPU-local while the Vulkan encoder consumes them.
use super::{D3dInput, PlaneEncoder, Result, capture, conversion};
use crate::native::Encoder;
use ::windows::{
    Win32::{
        Foundation::HANDLE,
        Graphics::{
            Direct3D::{D3D_FEATURE_LEVEL_11_0, ID3DBlob},
            Direct3D12::*,
            Dxgi::Common::{DXGI_FORMAT_R8_UNORM, DXGI_FORMAT_R16_UNORM},
        },
    },
    core::Interface,
};
use std::{
    ffi::c_void,
    mem::{ManuallyDrop, size_of},
    os::windows::io::AsRawHandle,
    sync::Arc,
    time::{Duration, Instant},
};
use vibeshine_sdk::{
    encoder::{BitDepth, Chroma, EncoderConfig, NativeFrame, NativeSync},
    lifecycle::CleanupFailure,
    logging::{FailureAction, Logger, Warning},
};

const WAIT: Duration = Duration::from_millis(250);

pub(super) struct Converter {
    planes: PlaneEncoder,
    hardware: Option<Hardware>,
    pending: Option<Pending>,
    permit: crate::windows_adapter::ConversionPermit,
    logger: Logger,
    ticket: u64,
}

struct Hardware {
    device: ID3D12Device,
    queue: ID3D12CommandQueue,
    allocator: ID3D12CommandAllocator,
    commands: ID3D12GraphicsCommandList,
    root: ID3D12RootSignature,
    heap: ID3D12DescriptorHeap,
    stride: usize,
    planes: [ID3D12Resource; 3],
    output: ID3D12Fence,
    output_handle: std::os::windows::io::OwnedHandle,
    pipelines: Vec<(conversion::Transfer, ID3D12PipelineState)>,
}

struct Pending {
    _frame: NativeFrame,
    _source: ID3D12Resource,
    _source_fence: Option<ID3D12Fence>,
    ticket: Option<u64>,
}

pub(super) enum Outcome {
    Encoded,
    /// Setup and command recording failed before any D3D12 work was queued.
    BeforeSubmit(NativeFrame, &'static str),
    Busy(NativeFrame),
}

impl Converter {
    pub(super) fn new(input: &D3dInput, config: &EncoderConfig, logger: &Logger) -> Result<Self> {
        let permit = input.adapter.reserve_conversion()?;
        // SAFETY: construction uses one private device on the same LUID as
        // the D3D11 source and Vulkan encoder. No command work is submitted.
        let (hardware, planes) = unsafe { Hardware::new(input, config, logger)? };
        Ok(Self {
            planes,
            hardware: Some(hardware),
            pending: None,
            permit,
            logger: logger.clone(),
            ticket: 0,
        })
    }

    #[cfg(test)]
    pub(super) fn is_high_priority(&self) -> bool {
        // SAFETY: the converter still owns the command queue.
        self.hardware.as_ref().is_some_and(|hardware| unsafe {
            hardware.queue.GetDesc().Priority == D3D12_COMMAND_QUEUE_PRIORITY_HIGH.0
        })
    }

    pub(super) fn encode(
        &mut self,
        input: &D3dInput,
        encoder: &mut Encoder,
        frame: NativeFrame,
        budget: usize,
        config: &EncoderConfig,
    ) -> Result<Outcome> {
        if self.pending.is_some() {
            return Err("A D3D12 conversion is still awaiting retirement");
        }
        let Some(ticket) = self
            .ticket
            .checked_add(1)
            .filter(|ticket| *ticket != u64::MAX)
        else {
            return Ok(Outcome::BeforeSubmit(
                frame,
                "The D3D12 conversion fence reached its limit",
            ));
        };
        let hardware = self
            .hardware
            .as_mut()
            .expect("an active conversion owns its hardware");
        // SAFETY: the source handle is owned by frame, with exact DXGI layout
        // verified by D3D11. The allocator, descriptor heap and planes are private.
        let (source, source_fence) = match unsafe { hardware.record(&frame, config) } {
            Ok(recorded) => recorded,
            Err(reason) => return Ok(Outcome::BeforeSubmit(frame, reason)),
        };
        if let Some((fence, value)) = &source_fence {
            // SAFETY: this is the SDK producer fence, with no work queued here.
            let completed = unsafe { fence.GetCompletedValue() };
            if completed == u64::MAX {
                return Err("The DXGI producer fence belongs to a lost device");
            }
            if completed < *value {
                return Ok(Outcome::Busy(frame));
            }
        }
        // Store the exact owners before a failed queue call could leave work in
        // flight. Cleanup retains them if no covering fence can be established.
        self.pending = Some(Pending {
            _frame: frame,
            _source: source,
            _source_fence: source_fence.as_ref().map(|(fence, _)| fence.clone()),
            ticket: None,
        });
        self.ticket = ticket;
        // SAFETY: the complete read set remains in Pending through submission.
        unsafe {
            if let Some((fence, value)) = &source_fence {
                hardware
                    .queue
                    .Wait(fence, *value)
                    .map_err(|_| "The D3D12 queue could not wait on the DXGI producer fence")?;
            }
            let recorded: ID3D12CommandList = hardware
                .commands
                .cast()
                .map_err(|_| "The D3D12 conversion command list is unavailable")?;
            hardware.queue.ExecuteCommandLists(&[Some(recorded)]);
            hardware
                .queue
                .Signal(&hardware.output, ticket)
                .map_err(|_| "D3D12 could not signal completion of the converted planes")?;
        }
        self.pending
            .as_mut()
            .expect("conversion has a source owner")
            .ticket = Some(ticket);
        let deadline = Instant::now() + WAIT;
        while !hardware.complete(ticket) {
            if hardware.device_removed() {
                return Err("The D3D12 conversion device was removed");
            }
            if Instant::now() >= deadline {
                return Err(input.interrupt(
                    "The D3D12 compute queue did not complete the conversion before its deadline",
                ));
            }
            std::thread::sleep(Duration::from_micros(200));
        }
        self.pending.take();
        let shared_handle =
            std::num::NonZeroUsize::new(hardware.output_handle.as_raw_handle() as usize)
                .ok_or("The D3D12 completion fence has no shareable handle")?;
        self.planes.encode(
            input,
            encoder,
            NativeSync::WindowsFence {
                shared_handle,
                value: ticket,
            },
            budget,
        )?;
        Ok(Outcome::Encoded)
    }
}

impl Drop for Converter {
    fn drop(&mut self) {
        let Some(mut pending) = self.pending.take() else {
            return;
        };
        let Some(hardware) = self.hardware.take() else {
            return;
        };
        if pending.ticket.is_none() {
            // A tail fence, when accepted, covers any possibly queued
            // Wait/Execute calls separately from the normal output signal.
            if let Some(tail) = self
                .ticket
                .checked_add(1)
                .filter(|value| *value != u64::MAX)
            {
                // SAFETY: the queue and its output fence stay owned here.
                if unsafe { hardware.queue.Signal(&hardware.output, tail) }.is_ok() {
                    pending.ticket = Some(tail);
                }
            }
        }
        if pending.ticket.is_some_and(|value| hardware.retired(value)) {
            return;
        }
        self.permit.block_adapter();
        CleanupFailure::new("D3D12 conversion completion has not been established").warn(
            &self.logger,
            "Retained a retiring PyroWave D3D12 conversion",
            "The outstanding GPU work keeps its exact source and output resources alive.",
        );
        let adapter = Arc::clone(self.permit.adapter());
        // A reaper can release a covered tail after it signals. A failed
        // tail or worker allocation must keep the exact native owners alive.
        let Some(value) = pending.ticket else {
            std::mem::forget((hardware, pending));
            return;
        };
        let held = ManuallyDrop::new((hardware, pending));
        let _ = std::thread::Builder::new()
            .name("vibe-pyrowave-d3d12-retire".into())
            .spawn(move || {
                while !held.0.retired(value) {
                    std::thread::sleep(Duration::from_millis(25));
                }
                drop(ManuallyDrop::into_inner(held));
                adapter.finish_retirement();
            });
    }
}

impl Hardware {
    unsafe fn new(
        input: &D3dInput,
        config: &EncoderConfig,
        logger: &Logger,
    ) -> Result<(Self, PlaneEncoder)> {
        // SAFETY: each COM pointer is returned by the selected device and
        // every descriptor and shader blob lives for its synchronous call.
        unsafe {
            let mut device = None;
            D3D12CreateDevice(
                &input.capture_device.adapter,
                D3D_FEATURE_LEVEL_11_0,
                &mut device,
            )
            .map_err(|_| "The selected DXGI adapter could not create a D3D12 device")?;
            let device: ID3D12Device = device.ok_or("D3D12 did not return its device")?;
            let queue = create_conversion_queue(logger, |priority| {
                device
                    .CreateCommandQueue(&D3D12_COMMAND_QUEUE_DESC {
                        Type: D3D12_COMMAND_LIST_TYPE_COMPUTE,
                        Priority: priority.0,
                        ..Default::default()
                    })
                    .map_err(|_| "The D3D12 driver rejected the requested compute queue priority")
            })?;
            let allocator: ID3D12CommandAllocator = device
                .CreateCommandAllocator(D3D12_COMMAND_LIST_TYPE_COMPUTE)
                .map_err(|_| "D3D12 could not allocate conversion commands")?;
            let commands: ID3D12GraphicsCommandList = device
                .CreateCommandList(
                    0,
                    D3D12_COMMAND_LIST_TYPE_COMPUTE,
                    &allocator,
                    None::<&ID3D12PipelineState>,
                )
                .map_err(|_| "D3D12 could not create the conversion command list")?;
            commands
                .Close()
                .map_err(|_| "D3D12 could not initialize the conversion command list")?;
            let root = root_signature(&device)?;
            let heap: ID3D12DescriptorHeap = device
                .CreateDescriptorHeap(&D3D12_DESCRIPTOR_HEAP_DESC {
                    Type: D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV,
                    NumDescriptors: 4,
                    Flags: D3D12_DESCRIPTOR_HEAP_FLAG_SHADER_VISIBLE,
                    NodeMask: 0,
                })
                .map_err(|_| "D3D12 could not allocate conversion descriptors")?;
            let stride = device
                .GetDescriptorHandleIncrementSize(D3D12_DESCRIPTOR_HEAP_TYPE_CBV_SRV_UAV)
                as usize;
            let dxgi_format = if config.bit_depth == BitDepth::Ten {
                DXGI_FORMAT_R16_UNORM
            } else {
                DXGI_FORMAT_R8_UNORM
            };
            let yuv444 = config.chroma == Chroma::Yuv444;
            let mut format_support = D3D12_FEATURE_DATA_FORMAT_SUPPORT {
                Format: dxgi_format,
                ..Default::default()
            };
            device
                .CheckFeatureSupport(
                    D3D12_FEATURE_FORMAT_SUPPORT,
                    std::ptr::from_mut(&mut format_support).cast(),
                    size_of::<D3D12_FEATURE_DATA_FORMAT_SUPPORT>() as u32,
                )
                .map_err(|_| "D3D12 could not query the negotiated plane format")?;
            if format_support.Support2.0 & D3D12_FORMAT_SUPPORT2_UAV_TYPED_STORE.0 == 0 {
                return Err("D3D12 cannot write the negotiated plane format as a typed UAV");
            }
            let mut handles = Vec::with_capacity(3);
            let mut planes = Vec::with_capacity(3);
            for index in 0..3 {
                let divisor = if index == 0 || yuv444 { 1 } else { 2 };
                let (texture, handle) = input.capture_device.create_conversion_plane(
                    config.width / divisor,
                    config.height / divisor,
                    dxgi_format,
                )?;
                let plane = open_resource(&device, HANDLE(handle.as_raw_handle()))?;
                device.CreateUnorderedAccessView(
                    &plane,
                    None::<&ID3D12Resource>,
                    Some(&D3D12_UNORDERED_ACCESS_VIEW_DESC {
                        Format: dxgi_format,
                        ViewDimension: D3D12_UAV_DIMENSION_TEXTURE2D,
                        ..Default::default()
                    }),
                    D3D12_CPU_DESCRIPTOR_HANDLE {
                        ptr: heap.GetCPUDescriptorHandleForHeapStart().ptr + (index + 1) * stride,
                    },
                );
                handles.push((texture, handle));
                planes.push(plane);
            }
            let encoder_planes = PlaneEncoder::new(
                input,
                config,
                std::array::from_fn(|index| handles[index].1.as_raw_handle() as usize),
            )?;
            let output: ID3D12Fence = device
                .CreateFence(0, D3D12_FENCE_FLAG_SHARED)
                .map_err(|_| "D3D12 could not allocate a shared conversion fence")?;
            let output_handle = capture::own_handle(
                device
                    .CreateSharedHandle(&output, None, 0x1000_0000, ::windows::core::PCWSTR::null())
                    .map_err(|_| "D3D12 could not export the conversion fence")?,
            )?;
            let hardware = Self {
                device,
                queue,
                allocator,
                commands,
                root,
                heap,
                stride,
                planes: planes
                    .try_into()
                    .map_err(|_| "D3D12 conversion requires exactly three planes")?,
                output,
                output_handle,
                pipelines: Vec::new(),
            };
            Ok((hardware, encoder_planes))
        }
    }

    fn complete(&self, value: u64) -> bool {
        // SAFETY: the fence is owned by this hardware instance.
        let done = unsafe { self.output.GetCompletedValue() };
        done != u64::MAX && done >= value
    }

    fn device_removed(&self) -> bool {
        // SAFETY: the adapter's D3D12 device is held by this conversion.
        unsafe { self.device.GetDeviceRemovedReason().is_err() }
    }

    fn retired(&self, value: u64) -> bool {
        self.complete(value) || self.device_removed()
    }

    unsafe fn record(
        &mut self,
        frame: &NativeFrame,
        config: &EncoderConfig,
    ) -> Result<(ID3D12Resource, Option<(ID3D12Fence, u64)>)> {
        // SAFETY: all frame handles are validated by the D3D11 adapter. The
        // command list and descriptor heap have no outstanding submissions.
        unsafe {
            let source = open_resource(&self.device, HANDLE(frame.resource.handle().get() as _))?;
            if !matches!(
                frame.resource.synchronization(),
                NativeSync::Ready | NativeSync::WindowsFence { .. }
            ) {
                return Err("D3D12 conversion requires a ready or timeline-fenced DXGI snapshot");
            }
            let producer = match frame.resource.synchronization() {
                NativeSync::WindowsFence {
                    shared_handle,
                    value,
                } => {
                    let mut fence = None;
                    self.device
                        .OpenSharedHandle(HANDLE(shared_handle.get() as _), &mut fence)
                        .map_err(|_| "D3D12 cannot open the DXGI producer fence")?;
                    Some((
                        fence.ok_or("D3D12 did not return the producer fence")?,
                        value,
                    ))
                }
                _ => None,
            };
            let transfer = super::conversion_transfer(frame, config)?;
            let yuv444 = config.chroma == Chroma::Yuv444;
            let pipeline = self.pipeline(transfer, yuv444)?;
            let source_desc = source.GetDesc();
            let view = D3D12_SHADER_RESOURCE_VIEW_DESC {
                Format: source_desc.Format,
                ViewDimension: D3D12_SRV_DIMENSION_TEXTURE2D,
                Shader4ComponentMapping: D3D12_DEFAULT_SHADER_4_COMPONENT_MAPPING,
                Anonymous: D3D12_SHADER_RESOURCE_VIEW_DESC_0 {
                    Texture2D: D3D12_TEX2D_SRV {
                        MipLevels: 1,
                        ..Default::default()
                    },
                },
            };
            self.device.CreateShaderResourceView(
                &source,
                Some(&view),
                self.heap.GetCPUDescriptorHandleForHeapStart(),
            );
            self.allocator
                .Reset()
                .map_err(|_| "The D3D12 conversion command allocator could not reset")?;
            self.commands
                .Reset(&self.allocator, &pipeline)
                .map_err(|_| "The D3D12 conversion command list could not reset")?;
            let transitions = |forward: bool| {
                std::array::from_fn::<_, 4, _>(|index| {
                    let (resource, state) = if index == 0 {
                        (&source, D3D12_RESOURCE_STATE_NON_PIXEL_SHADER_RESOURCE)
                    } else {
                        (
                            &self.planes[index - 1],
                            D3D12_RESOURCE_STATE_UNORDERED_ACCESS,
                        )
                    };
                    let (before, after) = if forward {
                        (D3D12_RESOURCE_STATE_COMMON, state)
                    } else {
                        (state, D3D12_RESOURCE_STATE_COMMON)
                    };
                    D3D12_RESOURCE_BARRIER {
                        Type: D3D12_RESOURCE_BARRIER_TYPE_TRANSITION,
                        Flags: D3D12_RESOURCE_BARRIER_FLAG_NONE,
                        Anonymous: D3D12_RESOURCE_BARRIER_0 {
                            Transition: ManuallyDrop::new(D3D12_RESOURCE_TRANSITION_BARRIER {
                                pResource: ManuallyDrop::new(Some(std::ptr::read(resource))),
                                Subresource: D3D12_RESOURCE_BARRIER_ALL_SUBRESOURCES,
                                StateBefore: before,
                                StateAfter: after,
                            }),
                        },
                    }
                })
            };
            self.commands.ResourceBarrier(&transitions(true));
            self.commands.SetComputeRootSignature(&self.root);
            self.commands.SetDescriptorHeaps(&[Some(self.heap.clone())]);
            let output = [config.width, config.height];
            set_constants(&self.commands, 0, &conversion::color_constants(config));
            set_constants(
                &self.commands,
                1,
                &conversion::luminance_constants(super::SDR_WHITE_NITS),
            );
            set_constants(
                &self.commands,
                2,
                &conversion::picture_constants(output, Some(([frame.width, frame.height], 0))),
            );
            let table = self.heap.GetGPUDescriptorHandleForHeapStart();
            self.commands.SetComputeRootDescriptorTable(3, table);
            self.commands.SetComputeRootDescriptorTable(
                4,
                D3D12_GPU_DESCRIPTOR_HANDLE {
                    ptr: table.ptr + self.stride as u64,
                },
            );
            let [width, height] = conversion::dispatch_groups(output, yuv444);
            self.commands.Dispatch(width, height, 1);
            self.commands.ResourceBarrier(&transitions(false));
            self.commands
                .Close()
                .map_err(|_| "The D3D12 conversion command list could not close")?;
            Ok((source, producer))
        }
    }

    fn pipeline(
        &mut self,
        transfer: conversion::Transfer,
        yuv444: bool,
    ) -> Result<ID3D12PipelineState> {
        if let Some((_, shader)) = self.pipelines.iter().find(|(kind, _)| *kind == transfer) {
            return Ok(shader.clone());
        }
        let source = conversion::compile(transfer, yuv444)?;
        // SAFETY: the compiled blob and retained root signature outlive the
        // synchronous pipeline creation call.
        let pipeline = unsafe {
            self.device
                .CreateComputePipelineState(&D3D12_COMPUTE_PIPELINE_STATE_DESC {
                    pRootSignature: ManuallyDrop::new(Some(std::ptr::read(&self.root))),
                    CS: bytecode(&source),
                    ..Default::default()
                })
        }
        .map_err(|_| "D3D12 could not create the color conversion pipeline")?;
        self.pipelines.push((transfer, pipeline));
        Ok(self
            .pipelines
            .last()
            .expect("pipeline was inserted")
            .1
            .clone())
    }
}

fn create_conversion_queue<T>(
    logger: &Logger,
    mut create: impl FnMut(D3D12_COMMAND_QUEUE_PRIORITY) -> Result<T>,
) -> Result<T> {
    if let Ok(queue) = create(D3D12_COMMAND_QUEUE_PRIORITY_HIGH) {
        return Ok(queue);
    }
    let queue = create(D3D12_COMMAND_QUEUE_PRIORITY_NORMAL)
        .map_err(|_| "The D3D12 driver rejected both compute queue priorities")?;
    let _ = logger.record_warning(
        Warning::new(
            "The D3D12 driver refused the high-priority compute queue",
            "The selected adapter did not create a high-priority conversion queue",
            "PyroWave conversion continues at normal D3D12 priority.",
        )
        .for_operation("pyrowave.d3d12.queue", FailureAction::Degrade),
    );
    Ok(queue)
}

fn bytecode(shader: &ID3DBlob) -> D3D12_SHADER_BYTECODE {
    // SAFETY: both pointers refer to the caller-owned compiler blob.
    unsafe {
        D3D12_SHADER_BYTECODE {
            pShaderBytecode: shader.GetBufferPointer(),
            BytecodeLength: shader.GetBufferSize(),
        }
    }
}

fn set_constants<const N: usize>(
    list: &ID3D12GraphicsCommandList,
    index: u32,
    constants: &[u32; N],
) {
    // SAFETY: the call copies constants synchronously into the command list.
    unsafe {
        list.SetComputeRoot32BitConstants(index, N as u32, constants.as_ptr().cast::<c_void>(), 0)
    };
}

fn open_resource(device: &ID3D12Device, handle: HANDLE) -> Result<ID3D12Resource> {
    let mut resource = None;
    // SAFETY: source and conversion planes each own a Windows shared handle.
    unsafe { device.OpenSharedHandle(handle, &mut resource) }
        .map_err(|_| "D3D12 could not open the shared DXGI texture")?;
    resource.ok_or("D3D12 did not return the shared texture")
}

fn root_signature(device: &ID3D12Device) -> Result<ID3D12RootSignature> {
    let ranges = [
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_SRV,
            NumDescriptors: 1,
            ..Default::default()
        },
        D3D12_DESCRIPTOR_RANGE {
            RangeType: D3D12_DESCRIPTOR_RANGE_TYPE_UAV,
            NumDescriptors: 3,
            ..Default::default()
        },
    ];
    let parameters = std::array::from_fn::<_, 5, _>(|index| {
        if index < 3 {
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_32BIT_CONSTANTS,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    Constants: D3D12_ROOT_CONSTANTS {
                        ShaderRegister: index as u32,
                        RegisterSpace: 0,
                        Num32BitValues: [16, 4, 8][index],
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            }
        } else {
            D3D12_ROOT_PARAMETER {
                ParameterType: D3D12_ROOT_PARAMETER_TYPE_DESCRIPTOR_TABLE,
                Anonymous: D3D12_ROOT_PARAMETER_0 {
                    DescriptorTable: D3D12_ROOT_DESCRIPTOR_TABLE {
                        NumDescriptorRanges: 1,
                        pDescriptorRanges: &ranges[index - 3],
                    },
                },
                ShaderVisibility: D3D12_SHADER_VISIBILITY_ALL,
            }
        }
    });
    let sampler = D3D12_STATIC_SAMPLER_DESC {
        Filter: D3D12_FILTER_MIN_MAG_MIP_LINEAR,
        AddressU: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressV: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        AddressW: D3D12_TEXTURE_ADDRESS_MODE_CLAMP,
        MaxAnisotropy: 1,
        ComparisonFunc: D3D12_COMPARISON_FUNC_NEVER,
        MaxLOD: f32::MAX,
        ..Default::default()
    };
    let desc = D3D12_ROOT_SIGNATURE_DESC {
        NumParameters: parameters.len() as u32,
        pParameters: parameters.as_ptr(),
        NumStaticSamplers: 1,
        pStaticSamplers: &sampler,
        Flags: D3D12_ROOT_SIGNATURE_FLAG_NONE,
    };
    let mut serialized = None;
    // SAFETY: descriptor pointers remain valid through serialization. The
    // root signature creation extracts the contents while the blob lives.
    unsafe {
        D3D12SerializeRootSignature(&desc, D3D_ROOT_SIGNATURE_VERSION_1, &mut serialized, None)
            .map_err(|_| "D3D12 could not serialize the conversion root signature")?;
        let blob = serialized.ok_or("D3D12 did not return the conversion root signature")?;
        let bytes =
            std::slice::from_raw_parts(blob.GetBufferPointer().cast::<u8>(), blob.GetBufferSize());
        device
            .CreateRootSignature(0, bytes)
            .map_err(|_| "D3D12 could not create the conversion root signature")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::mpsc;
    use vibeshine_sdk::logging::Diagnostic;

    #[test]
    fn panicking_diagnostic_sink_keeps_the_successful_normal_queue() {
        let mut attempted = Vec::new();
        let (warnings, recorded) = mpsc::channel();
        let logger = Logger::with_diagnostics(move |diagnostic| {
            assert!(matches!(diagnostic, Diagnostic::Warning(warning)
                if warning.operation == "pyrowave.d3d12.queue"
                && warning.action == FailureAction::Degrade
                && warning.outcome.contains("normal D3D12 priority")));
            warnings.send(()).unwrap();
            panic!("a broken diagnostic sink");
        });
        let queue = create_conversion_queue(&logger, |priority| {
            attempted.push(priority);
            if priority == D3D12_COMMAND_QUEUE_PRIORITY_HIGH {
                Err("fixture driver rejects high priority")
            } else {
                Ok(priority)
            }
        })
        .unwrap();
        assert_eq!(queue, D3D12_COMMAND_QUEUE_PRIORITY_NORMAL);
        assert_eq!(
            attempted,
            [
                D3D12_COMMAND_QUEUE_PRIORITY_HIGH,
                D3D12_COMMAND_QUEUE_PRIORITY_NORMAL,
            ]
        );
        recorded
            .try_recv()
            .expect("the warning reached its scoped sink");
    }
}
