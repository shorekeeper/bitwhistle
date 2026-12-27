//! Asynchronous Vulkan spectrum observations on the renderer-owned device.
//! One storage buffer, descriptor set, compute pipeline and command buffer serve batches of one through eight observations. At most one batch is outstanding. Fence polling uses zero timeout.
//! Each observation contains 2048 signed PCM samples. The host applies cached Hann coefficients and bit reversal. A shared forward-rotation table precedes all observations in storage. One workgroup performs one complete FFT; each result contains 257 levels spanning 0..6000 Hz. Physical decoders remain CPU-owned and independent of these visual spectra.
//! Host writes are flushed before submission. A host-to-compute buffer barrier makes input visible; a compute-to-host barrier orders output before readback. After the submission fence signals, noncoherent mappings are invalidated. Host access to mapped storage happens before submission and after the fence.
//! Results carry the caller's ticket. The view retains capture session, sample coordinate and generation beside that ticket. Obsolete results can be discarded without interrupting native audio.
//! Resource construction is lazy and fallible. Failed construction destroys every successfully created object. Destruction of an active object requires the renderer to have completed its device-idle teardown step.
//! Work rate is controlled by observation admission and one outstanding job. It bounds submissions. Queue scheduling, device clocks, driver compilation and other applications remain driver-controlled.

use std::ffi::c_char;

use crate::core::{Error, Result};

use super::device::Device;
use super::memory::{as_bytes, Buffer, Location};
use super::vk::*;

const SAMPLES: usize = 2048;
const BINS: usize = 257;
const MAX_BATCH: usize = 8;
const ROTATION_FLOATS: usize = SAMPLES;
const OBSERVATION_FLOATS: usize = SAMPLES + BINS;
const TOTAL_FLOATS: usize = ROTATION_FLOATS + MAX_BATCH * OBSERVATION_FLOATS;
const BUFFER_BYTES: usize = TOTAL_FLOATS * 4;
const STORAGE_BUFFER: u32 = 7;
const COMPUTE_STAGE: u32 = 0x0000_0800;
const HOST_STAGE: u32 = 0x0000_4000;
const SHADER_READ: u32 = 0x0000_0020;
const SHADER_WRITE: u32 = 0x0000_0040;
const HOST_READ: u32 = 0x0000_2000;
const HOST_WRITE: u32 = 0x0000_4000;

pub(super) struct SpectrumCompute {
    descriptor_layout: VkDescriptorSetLayout,
    descriptor_pool: VkDescriptorPool,
    descriptor: VkDescriptorSet,
    layout: VkPipelineLayout,
    pipeline: VkPipeline,
    command_pool: VkCommandPool,
    command: VkCommandBuffer,
    fence: VkFence,
    buffer: Option<Buffer>,
    pending: Option<(u64, usize)>,
    window: [f32; SAMPLES],
    reverse: [usize; SAMPLES],
    input: Vec<f32>,
}

impl SpectrumCompute {
    pub fn new(device: &Device) -> Result<Self> {
        let mut value = Self {
            descriptor_layout: VK_NULL_HANDLE,
            descriptor_pool: VK_NULL_HANDLE,
            descriptor: VK_NULL_HANDLE,
            layout: VK_NULL_HANDLE,
            pipeline: VK_NULL_HANDLE,
            command_pool: VK_NULL_HANDLE,
            command: std::ptr::null_mut(),
            fence: VK_NULL_HANDLE,
            buffer: None,
            pending: None,
            window: [0.0; SAMPLES],
            reverse: [0; SAMPLES],
            input: vec![0.0; TOTAL_FLOATS],
        };

        for (index, coefficient) in value.window.iter_mut().enumerate() {
            *coefficient = 0.5 - 0.5 * (
                std::f32::consts::TAU * index as f32 / (SAMPLES - 1) as f32
            ).cos();
        }

        for (index, destination) in value.reverse.iter_mut().enumerate() {
            *destination = (index as u32).reverse_bits() as usize >> (32 - 11);
        }
        for index in 0..SAMPLES / 2 {
            let (sine, cosine) = (
                -std::f64::consts::TAU * index as f64 / SAMPLES as f64
            ).sin_cos();
            value.input[index * 2] = cosine as f32;
            value.input[index * 2 + 1] = sine as f32;
        }

        if let Err(error) = value.create(device) {
            value.destroy(device);
            return Err(error);
        }
        crate::log_info!(
            "signal", "GPU spectrum ready device={:?} samples={} bins={} buffer_bytes={}",
            device.name, SAMPLES, BINS, BUFFER_BYTES,
        );
        Ok(value)
    }

    fn create(&mut self, device: &Device) -> Result<()> {
        self.buffer = Some(Buffer::new(
            device,
            BUFFER_BYTES as u64,
            VK_BUFFER_USAGE_STORAGE_BUFFER_BIT,
            Location::HostVisible,
        )?);

        let binding = VkDescriptorSetLayoutBinding {
            binding: 0,
            descriptorType: STORAGE_BUFFER,
            descriptorCount: 1,
            stageFlags: VK_SHADER_STAGE_COMPUTE_BIT,
            pImmutableSamplers: std::ptr::null(),
        };
        let descriptor_info = VkDescriptorSetLayoutCreateInfo {
            bindingCount: 1,
            pBindings: &binding,
            ..Default::default()
        };
        check("spectrum descriptor layout", unsafe {
            (device.fns.create_descriptor_set_layout)(
                device.handle, &descriptor_info, NO_ALLOCATOR,
                &mut self.descriptor_layout,
            )
        })?;

        let pool_size = VkDescriptorPoolSize {
            type_: STORAGE_BUFFER,
            descriptorCount: 1,
        };
        let pool_info = VkDescriptorPoolCreateInfo {
            maxSets: 1,
            poolSizeCount: 1,
            pPoolSizes: &pool_size,
            ..Default::default()
        };
        check("spectrum descriptor pool", unsafe {
            (device.fns.create_descriptor_pool)(
                device.handle, &pool_info, NO_ALLOCATOR, &mut self.descriptor_pool,
            )
        })?;

        let allocate = VkDescriptorSetAllocateInfo {
            descriptorPool: self.descriptor_pool,
            descriptorSetCount: 1,
            pSetLayouts: &self.descriptor_layout,
            ..Default::default()
        };
        check("spectrum descriptor set", unsafe {
            (device.fns.allocate_descriptor_sets)(
                device.handle, &allocate, &mut self.descriptor,
            )
        })?;

        let buffer = self.buffer.as_ref().unwrap();
        let buffer_info = VkDescriptorBufferInfo {
            buffer: buffer.handle,
            offset: 0,
            range: BUFFER_BYTES as u64,
        };
        let write = VkWriteDescriptorSet {
            dstSet: self.descriptor,
            descriptorCount: 1,
            descriptorType: STORAGE_BUFFER,
            pBufferInfo: &buffer_info,
            ..Default::default()
        };
        unsafe {
            (device.fns.update_descriptor_sets)(
                device.handle, 1, &write, 0, std::ptr::null(),
            );
        }

        let layout_info = VkPipelineLayoutCreateInfo {
            setLayoutCount: 1,
            pSetLayouts: &self.descriptor_layout,
            ..Default::default()
        };
        check("spectrum pipeline layout", unsafe {
            (device.fns.create_pipeline_layout)(
                device.handle, &layout_info, NO_ALLOCATOR, &mut self.layout,
            )
        })?;

        let words = super::signal_shader::spectrum();
        let module_info = VkShaderModuleCreateInfo {
            codeSize: words.len() * 4,
            pCode: words.as_ptr(),
            ..Default::default()
        };
        let mut module = VK_NULL_HANDLE;
        check("spectrum shader module", unsafe {
            (device.fns.create_shader_module)(
                device.handle, &module_info, NO_ALLOCATOR, &mut module,
            )
        })?;

        let pipeline_info = VkComputePipelineCreateInfo {
            stage: VkPipelineShaderStageCreateInfo {
                stage: VK_SHADER_STAGE_COMPUTE_BIT,
                module,
                pName: b"main\0".as_ptr() as *const c_char,
                ..Default::default()
            },
            layout: self.layout,
            basePipelineIndex: -1,
            ..Default::default()
        };
        let result = unsafe {
            (device.fns.create_compute_pipelines)(
                device.handle, VK_NULL_HANDLE, 1, &pipeline_info,
                NO_ALLOCATOR, &mut self.pipeline,
            )
        };
        unsafe {
            (device.fns.destroy_shader_module)(device.handle, module, NO_ALLOCATOR);
        }
        check("spectrum compute pipeline", result)?;

        let command_info = VkCommandPoolCreateInfo {
            flags: VK_COMMAND_POOL_CREATE_TRANSIENT_BIT,
            queueFamilyIndex: device.graphics_family,
            ..Default::default()
        };
        check("spectrum command pool", unsafe {
            (device.fns.create_command_pool)(
                device.handle, &command_info, NO_ALLOCATOR, &mut self.command_pool,
            )
        })?;

        let command_allocate = VkCommandBufferAllocateInfo {
            commandPool: self.command_pool,
            level: VK_COMMAND_BUFFER_LEVEL_PRIMARY,
            commandBufferCount: 1,
            ..Default::default()
        };
        check("spectrum command buffer", unsafe {
            (device.fns.allocate_command_buffers)(
                device.handle, &command_allocate, &mut self.command,
            )
        })?;

        let fence_info = VkFenceCreateInfo {
            flags: VK_FENCE_CREATE_SIGNALED_BIT,
            ..Default::default()
        };
        check("spectrum fence", unsafe {
            (device.fns.create_fence)(
                device.handle, &fence_info, NO_ALLOCATOR, &mut self.fence,
            )
        })
    }

    /// Admits one observation only after the preceding result was polled.
    /// Input holds one through eight fixed-size windows. The caller retains each window's sample-time coordinate independently of GPU storage. Buffer and command pool mutation precede submission, never GPU completion.
    pub fn submit(
        &mut self,
        device: &Device,
        ticket: u64,
        samples: &[i16],
    ) -> Result<bool> {
        if self.pending.is_some() {
            return Ok(false);
        }
        if samples.is_empty() || samples.len() % SAMPLES != 0
            || samples.len() / SAMPLES > MAX_BATCH
        {
            return Err(Error::data("GPU FFT requires one through eight complete windows"));
        }
        let count = samples.len() / SAMPLES;
        for observation in 0..count {
            let base = ROTATION_FLOATS + observation * OBSERVATION_FLOATS;
            for index in 0..SAMPLES {
                self.input[base + self.reverse[index]] =
                    samples[observation * SAMPLES + index] as f32
                        / 32768.0 * self.window[index];
            }
            self.input[base + SAMPLES..base + OBSERVATION_FLOATS].fill(-120.0);
        }

        let bytes = (ROTATION_FLOATS + count * OBSERVATION_FLOATS) * 4;
        let buffer = self.buffer.as_ref().unwrap();
        buffer.write(0, as_bytes(&self.input[..bytes / 4]));
        buffer.flush(device)?;

        check("spectrum command reset", unsafe {
            (device.fns.reset_command_pool)(device.handle, self.command_pool, 0)
        })?;
        let begin = VkCommandBufferBeginInfo {
            flags: VK_COMMAND_BUFFER_USAGE_ONE_TIME_SUBMIT_BIT,
            ..Default::default()
        };
        check("spectrum command begin", unsafe {
            (device.fns.begin_command_buffer)(self.command, &begin)
        })?;

        let to_compute = VkBufferMemoryBarrier {
            srcAccessMask: HOST_WRITE,
            dstAccessMask: SHADER_READ | SHADER_WRITE,
            srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            buffer: buffer.handle,
            offset: 0,
            size: bytes as u64,
            ..Default::default()
        };
        let to_host = VkBufferMemoryBarrier {
            srcAccessMask: SHADER_WRITE,
            dstAccessMask: HOST_READ,
            srcQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            dstQueueFamilyIndex: VK_QUEUE_FAMILY_IGNORED,
            buffer: buffer.handle,
            offset: (ROTATION_FLOATS * 4) as u64,
            size: (count * OBSERVATION_FLOATS * 4) as u64,
            ..Default::default()
        };

        unsafe {
            (device.fns.cmd_pipeline_barrier)(
                self.command, HOST_STAGE, COMPUTE_STAGE, 0,
                0, std::ptr::null(), 1, &to_compute, 0, std::ptr::null(),
            );
            (device.fns.cmd_bind_pipeline)(
                self.command, VK_PIPELINE_BIND_POINT_COMPUTE, self.pipeline,
            );
            (device.fns.cmd_bind_descriptor_sets)(
                self.command, VK_PIPELINE_BIND_POINT_COMPUTE, self.layout,
                0, 1, &self.descriptor, 0, std::ptr::null(),
            );
            (device.fns.cmd_dispatch)(self.command, count as u32, 1, 1);
            (device.fns.cmd_pipeline_barrier)(
                self.command, COMPUTE_STAGE, HOST_STAGE, 0,
                0, std::ptr::null(), 1, &to_host, 0, std::ptr::null(),
            );
        }

        check("spectrum command end", unsafe {
            (device.fns.end_command_buffer)(self.command)
        })?;
        let submit = VkSubmitInfo {
            commandBufferCount: 1,
            pCommandBuffers: &self.command,
            ..Default::default()
        };
        check("spectrum fence reset", unsafe {
            (device.fns.reset_fences)(device.handle, 1, &self.fence)
        })?;
        check("spectrum queue submit", unsafe {
            (device.fns.queue_submit)(device.graphics_queue, 1, &submit, self.fence)
        })?;
        self.pending = Some((ticket, count));
        Ok(true)
    }

    /// Returns all completed FFT observations without waiting or resubmission.
    /// Mapped output is read only after the submission fence signals. The batch count comes from admitted input, not from writable shader metadata.
    pub fn poll(
        &mut self,
        device: &Device,
    ) -> Result<Option<(u64, Vec<[f32; BINS]>)>> {
        let Some((ticket, count)) = self.pending else {
            return Ok(None);
        };
        let ready = unsafe {
            (device.fns.wait_for_fences)(
                device.handle, 1, &self.fence, VK_TRUE, 0,
            )
        };
        match ready {
            VK_TIMEOUT => return Ok(None),
            VK_SUCCESS => {}
            other => return Err(vk_err("spectrum fence poll", other)),
        }

        let buffer = self.buffer.as_ref().unwrap();
        buffer.invalidate(device)?;
        let mut output = Vec::with_capacity(count);
        for observation in 0..count {
            let base = ROTATION_FLOATS + observation * OBSERVATION_FLOATS + SAMPLES;
            let mut levels = [-120.0f32; BINS];
            for (index, value) in levels.iter_mut().enumerate() {
                let observed = unsafe {
                    buffer.mapped.add((base + index) * 4).cast::<f32>().read()
                };
                if !observed.is_finite() {
                    self.pending = None;
                    return Err(Error::data("GPU FFT returned a nonfinite level"));
                }
                *value = observed.clamp(-120.0, 0.0);
            }
            output.push(levels);
        }

        self.pending = None;
        Ok(Some((ticket, output)))
    }

    /// Releases resources after construction failure or renderer device-idle.
    pub fn destroy(&mut self, device: &Device) {
        unsafe {
            if self.command_pool != VK_NULL_HANDLE {
                (device.fns.destroy_command_pool)(
                    device.handle, self.command_pool, NO_ALLOCATOR,
                );
                self.command_pool = VK_NULL_HANDLE;
            }
            if self.fence != VK_NULL_HANDLE {
                (device.fns.destroy_fence)(device.handle, self.fence, NO_ALLOCATOR);
                self.fence = VK_NULL_HANDLE;
            }
            if self.pipeline != VK_NULL_HANDLE {
                (device.fns.destroy_pipeline)(
                    device.handle, self.pipeline, NO_ALLOCATOR,
                );
                self.pipeline = VK_NULL_HANDLE;
            }
            if self.layout != VK_NULL_HANDLE {
                (device.fns.destroy_pipeline_layout)(
                    device.handle, self.layout, NO_ALLOCATOR,
                );
                self.layout = VK_NULL_HANDLE;
            }
            if self.descriptor_pool != VK_NULL_HANDLE {
                (device.fns.destroy_descriptor_pool)(
                    device.handle, self.descriptor_pool, NO_ALLOCATOR,
                );
                self.descriptor_pool = VK_NULL_HANDLE;
            }
            if self.descriptor_layout != VK_NULL_HANDLE {
                (device.fns.destroy_descriptor_set_layout)(
                    device.handle, self.descriptor_layout, NO_ALLOCATOR,
                );
                self.descriptor_layout = VK_NULL_HANDLE;
            }
        }
        if let Some(mut buffer) = self.buffer.take() {
            buffer.destroy(device);
        }
        self.pending = None;
    }
}