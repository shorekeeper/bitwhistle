//! Buffer allocation helpers.
//! One allocation per buffer. That is acceptable because the renderer creates a handful of long lived buffers and never allocates per object; a suballocator only pays for itself once the second pattern appears.

use std::ffi::c_void;

use crate::core::{Error, Result};
use crate::render::device::Device;
use crate::render::vk::*;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Location {
    /// Mapped permanently, written by the processor each frame.
    HostVisible,

}

pub struct Buffer {
    pub handle: VkBuffer,
    pub memory: VkDeviceMemory,
    pub size: VkDeviceSize,
    /// Null for a device local allocation.
    pub mapped: *mut u8,
    coherent: bool,
}

impl Buffer {
    pub fn new(
        device: &Device,
        size: VkDeviceSize,
        usage: VkBufferUsageFlags,
        location: Location,
    ) -> Result<Buffer> {
        let size = size.max(256);
        let info = VkBufferCreateInfo {
            size,
            usage,
            sharingMode: VK_SHARING_MODE_EXCLUSIVE,
            ..Default::default()
        };

        let mut handle: VkBuffer = VK_NULL_HANDLE;
        check("vkCreateBuffer", unsafe {
            (device.fns.create_buffer)(device.handle, &info, NO_ALLOCATOR, &mut handle)
        })?;

        let mut req = VkMemoryRequirements::default();
        unsafe {
            (device.fns.get_buffer_memory_requirements)(device.handle, handle, &mut req);
        }

        // Coherent host memory is preferred so no flush is needed. When the implementation offers none, the writes are flushed explicitly.
        let (wanted, fallback) = match location {
            Location::HostVisible => (
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT | VK_MEMORY_PROPERTY_HOST_COHERENT_BIT,
                VK_MEMORY_PROPERTY_HOST_VISIBLE_BIT,
            ),

        };
        let (type_index, coherent) = match device.find_memory_type(req.memoryTypeBits, wanted) {
            Some(i) => (i, true),
            None => {
                let i = device
                    .find_memory_type(req.memoryTypeBits, fallback)
                    .ok_or_else(|| Error::vulkan("no compatible memory type for buffer"))?;
                (i, false)
            }
        };

        let alloc = VkMemoryAllocateInfo {
            allocationSize: req.size,
            memoryTypeIndex: type_index,
            ..Default::default()
        };
        let mut memory: VkDeviceMemory = VK_NULL_HANDLE;
        check("vkAllocateMemory", unsafe {
            (device.fns.allocate_memory)(device.handle, &alloc, NO_ALLOCATOR, &mut memory)
        })?;
        check("vkBindBufferMemory", unsafe {
            (device.fns.bind_buffer_memory)(device.handle, handle, memory, 0)
        })?;

        let mapped = if location == Location::HostVisible {
            let mut address: *mut c_void = std::ptr::null_mut();
            check("vkMapMemory", unsafe {
                (device.fns.map_memory)(
                    device.handle,
                    memory,
                    0,
                    VK_WHOLE_SIZE,
                    0,
                    &mut address,
                )
            })?;
            address as *mut u8
        } else {
            std::ptr::null_mut()
        };

        Ok(Buffer { handle, memory, size, mapped, coherent })
    }

    /// Copies into the mapped range.
    /// The caller guarantees the buffer is not in use by the device, normally by waiting on the frame fence first.
    pub fn write(&self, offset: VkDeviceSize, data: &[u8]) {
        assert!(!self.mapped.is_null(), "write on a device local buffer");
        let end = offset.checked_add(data.len() as VkDeviceSize);
        assert!(
            end.map_or(false, |end| end <= self.size),
            "mapped buffer write exceeds its logical allocation"
        );
        unsafe {
            std::ptr::copy_nonoverlapping(
                data.as_ptr(),
                self.mapped.add(offset as usize),
                data.len(),
            );
        }
    }

    /// Makes host writes visible to the device.
    /// The whole allocation is flushed from offset nought, which the specification permits at any non coherent atom size, so the device limit never has to be consulted. A partial range would have to be rounded to that atom, and the saving would be nothing: these buffers are rewritten in full every frame.
    pub fn invalidate(&self, device: &Device) -> Result<()> {
        if self.coherent || self.mapped.is_null() {
            return Ok(());
        }
        let range = VkMappedMemoryRange {
            memory: self.memory,
            offset: 0,
            size: VK_WHOLE_SIZE,
            ..Default::default()
        };
        check("vkInvalidateMappedMemoryRanges", unsafe {
            (device.fns.invalidate_mapped_memory_ranges)(
                device.handle, 1, &range,
            )
        })
    }

    /// Makes preceding host writes visible before submission.
    pub fn flush(&self, device: &Device) -> Result<()> {
        if self.coherent || self.mapped.is_null() {
            return Ok(());
        }
        let range = VkMappedMemoryRange {
            memory: self.memory,
            offset: 0,
            size: VK_WHOLE_SIZE,
            ..Default::default()
        };
        check("vkFlushMappedMemoryRanges", unsafe {
            (device.fns.flush_mapped_memory_ranges)(device.handle, 1, &range)
        })
    }



    pub fn destroy(&mut self, device: &Device) {
        unsafe {
            if !self.mapped.is_null() {
                (device.fns.unmap_memory)(device.handle, self.memory);
                self.mapped = std::ptr::null_mut();
            }
            if self.handle != VK_NULL_HANDLE {
                (device.fns.destroy_buffer)(device.handle, self.handle, NO_ALLOCATOR);
            }
            if self.memory != VK_NULL_HANDLE {
                (device.fns.free_memory)(device.handle, self.memory, NO_ALLOCATOR);
            }
        }
        self.handle = VK_NULL_HANDLE;
        self.memory = VK_NULL_HANDLE;
    }
}

/// Host visible buffer that grows when a frame needs more room.
/// Growth is geometric so a busy waterfall does not reallocate every frame.
pub struct DynamicBuffer {
    pub buffer: Buffer,
    usage: VkBufferUsageFlags,
}

impl DynamicBuffer {
    pub fn new(
        device: &Device,
        size: usize,
        usage: VkBufferUsageFlags,
    ) -> Result<DynamicBuffer> {
        let buffer = Buffer::new(device, size as VkDeviceSize, usage, Location::HostVisible)?;
        Ok(DynamicBuffer { buffer, usage })
    }

    /// Ensures capacity.
    /// Safe only when the previous contents are no longer referenced by the device, because the old allocation is released immediately.
    pub fn reserve(&mut self, device: &Device, bytes: usize) -> Result<()> {
        if bytes as VkDeviceSize <= self.buffer.size {
            return Ok(());
        }
        let mut new_size = self.buffer.size.max(256);
        while new_size < bytes as VkDeviceSize {
            new_size *= 2;
        }
        crate::log_debug!(
            "render",
            "dynamic buffer grows {} to {} bytes",
            self.buffer.size,
            new_size
        );
        let mut old = std::mem::replace(
            &mut self.buffer,
            Buffer::new(device, new_size, self.usage, Location::HostVisible)?,
        );
        old.destroy(device);
        Ok(())
    }

    pub fn write(&self, data: &[u8]) {
        if !data.is_empty() {
            self.buffer.write(0, data);
        }
    }

    pub fn destroy(&mut self, device: &Device) {
        self.buffer.destroy(device);
    }
}

/// Closed set of initialized, padding-free upload representations.
/// Copy alone does not prove that a structure has initialized padding bytes. Only primitives, arrays of those representations and the pinned GUI vertex layout are admitted. The private seal prevents an unrelated structure from acquiring this conversion through an external implementation.
mod upload_layout {
    pub trait Sealed {}

    impl Sealed for u8 {}
    impl Sealed for u32 {}
    impl Sealed for f32 {}
    impl Sealed for crate::render::batch::Vertex {}

    impl<T: super::UploadPod, const N: usize> Sealed for [T; N] {}
}

pub trait UploadPod: Copy + upload_layout::Sealed {}

impl UploadPod for u8 {}
impl UploadPod for u32 {}
impl UploadPod for f32 {}
impl UploadPod for crate::render::batch::Vertex {}
impl<T: UploadPod, const N: usize> UploadPod for [T; N] {}

/// Borrows initialized upload storage as bytes without allocating.
/// The returned slice shares the lifetime and immutable borrow of the source. Vertex contains no padding: two float pairs occupy bytes 0 through 15, colour occupies 16 through 19, and the mode word occupies 20 through 23.
pub fn as_bytes<T: UploadPod>(slice: &[T]) -> &[u8] {
    unsafe {
        std::slice::from_raw_parts(
            slice.as_ptr() as *const u8,
            std::mem::size_of_val(slice),
        )
    }
}

#[cfg(test)]
mod upload_tests {
    use std::mem::{offset_of, size_of};

    use super::*;
    use crate::render::batch::Vertex;

    #[test]
    fn gui_upload_layout_has_no_padding() {
        assert_eq!(size_of::<Vertex>(), 24);
        assert_eq!(offset_of!(Vertex, pos), 0);
        assert_eq!(offset_of!(Vertex, uv), 8);
        assert_eq!(offset_of!(Vertex, color), 16);
        assert_eq!(offset_of!(Vertex, mode), 20);

        let words = [1u32, 2u32];
        assert_eq!(as_bytes(&words).len(), 8);
    }
}