//! Metal heaps of one guest process.
//!
//! Every resource of a heap gets memory of its own, and only the accounting follows the heap.
//! Metal leaves the contents of resources that share memory undefined, so an app cannot rely on
//! the sharing.

use std::collections::BTreeMap;

use metal2vulkan_runtime::{Device, PixelFormat, TextureDescriptor, TextureType};

use super::VulkanHost;

struct HostedHeap {
    size: u64,
    used: u64,
}

/// Heaps, and the bytes their resources take in them.
#[derive(Default)]
pub(crate) struct ProcessHeaps {
    heaps: BTreeMap<u32, HostedHeap>,
    /// Resource ref to its heap and bytes.
    parts: BTreeMap<u32, (u32, u64)>,
}

impl ProcessHeaps {
    fn get(&self, heap_ref: u32) -> Result<&HostedHeap, String> {
        self.heaps
            .get(&heap_ref)
            .ok_or_else(|| format!("unknown heap ref {heap_ref}"))
    }

    fn reserve(&mut self, heap_ref: u32, bytes: u64) -> Result<(), String> {
        let heap = self
            .heaps
            .get_mut(&heap_ref)
            .ok_or_else(|| format!("unknown heap ref {heap_ref}"))?;
        heap.used = heap
            .used
            .checked_add(bytes)
            .filter(|used| *used <= heap.size)
            .ok_or_else(|| format!("heap {heap_ref} has no room for {bytes} bytes"))?;
        Ok(())
    }

    fn release(&mut self, heap_ref: u32, bytes: u64) {
        if let Some(heap) = self.heaps.get_mut(&heap_ref) {
            heap.used = heap.used.saturating_sub(bytes);
        }
    }

    pub(crate) fn remove(&mut self, heap_ref: u32) -> bool {
        self.heaps.remove(&heap_ref).is_some()
    }

    /// The resource is gone, or other resources may take its place from now on.
    pub(crate) fn free_part(&mut self, resource_ref: u32) {
        if let Some((heap_ref, bytes)) = self.parts.remove(&resource_ref) {
            self.release(heap_ref, bytes);
        }
    }
}

/// A texel's bytes in a texture buffer, from the ranges of `MTLPixelFormat` values.
pub(crate) const fn texel_bytes(pixel_format: PixelFormat) -> u64 {
    match pixel_format as u32 {
        0..=19 => 1,
        20..=49 => 2,
        50..=99 => 4,
        100..=119 => 8,
        _ => 16,
    }
}

fn texture_size_and_align(device: &Device, desc: &TextureDescriptor) -> Result<(u64, u64), String> {
    if desc.texture_type == TextureType::TextureBuffer {
        device
            .minimum_texture_buffer_alignment(desc.pixel_format)
            .map_err(|e| format!("minimum_texture_buffer_alignment failed: {e}"))?;
        let bytes = u64::from(desc.width) * texel_bytes(desc.pixel_format);
        let sized = device.heap_buffer_size_and_align(bytes, 0);
        return Ok((sized.size, sized.align));
    }
    device
        .heap_texture_size_and_align(desc)
        .map(|sized| (sized.size, sized.align))
        .map_err(|e| format!("heap_texture_size_and_align failed: {e}"))
}

fn round_up((size, align): (u64, u64)) -> Result<u64, String> {
    size.checked_next_multiple_of(align)
        .ok_or_else(|| format!("no whole multiple of {align} for {size} bytes"))
}

impl VulkanHost {
    /// Return the bytes and the alignment a texture takes in a heap.
    ///
    /// # Errors
    /// Returns an error for an unknown process or a texture that cannot be placed in a heap.
    pub fn heap_texture_size_and_align(
        &self,
        process_ref: u64,
        desc: &TextureDescriptor,
    ) -> Result<(u64, u64), String> {
        self.process_scope(process_ref)?;
        texture_size_and_align(&self.device, desc)
    }

    /// Return the bytes and the alignment a buffer of `length` bytes takes in a heap.
    ///
    /// # Errors
    /// Returns an error for an unknown process.
    pub fn heap_buffer_size_and_align(
        &self,
        process_ref: u64,
        length: u64,
    ) -> Result<(u64, u64), String> {
        self.process_scope(process_ref)?;
        let sized = self.device.heap_buffer_size_and_align(length, 0);
        Ok((sized.size, sized.align))
    }

    /// `newHeapWithDescriptor:`.
    ///
    /// # Errors
    /// Returns an error for an unknown process or a heap without bytes.
    pub fn new_heap(&self, process_ref: u64, size: u64) -> Result<u32, String> {
        if size == 0 {
            return Err("a heap needs at least one byte".to_owned());
        }
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let ref_id = proc.alloc_ref()?;
        let heap = HostedHeap { size, used: 0 };
        proc.heaps.heaps.insert(ref_id, heap);
        Ok(ref_id)
    }

    /// Return the size of a heap and the bytes its resources take.
    ///
    /// # Errors
    /// Returns an error for an unknown process or heap.
    pub fn heap_usage(&self, process_ref: u64, heap_ref: u32) -> Result<(u64, u64), String> {
        let handle = self.process(process_ref)?;
        let proc = handle.lock()?;
        let heap = proc.heaps.get(heap_ref)?;
        Ok((heap.size, heap.used))
    }

    /// A heap's `newTextureWithDescriptor:`.
    ///
    /// # Errors
    /// Returns an error for an unknown heap, a full heap or an invalid descriptor.
    pub fn new_heap_texture(
        &self,
        process_ref: u64,
        heap_ref: u32,
        raw_desc: &[u8],
    ) -> Result<u32, String> {
        let desc = super::decode_texture_descriptor(raw_desc)?;
        let bytes = round_up(self.heap_texture_size_and_align(process_ref, &desc)?)?;
        self.new_in_heap(process_ref, heap_ref, bytes, || {
            let (ref_id, ..) = self.new_texture(process_ref, raw_desc, false, 0)?;
            Ok(ref_id)
        })
    }

    /// A heap's `newBufferWithLength:options:`.
    ///
    /// # Errors
    /// Returns an error for an unknown heap, a full heap or invalid options.
    pub fn new_heap_buffer(
        &self,
        process_ref: u64,
        heap_ref: u32,
        length: u64,
        options: u64,
    ) -> Result<u32, String> {
        let bytes = round_up(self.heap_buffer_size_and_align(process_ref, length)?)?;
        self.new_in_heap(process_ref, heap_ref, bytes, || {
            let (ref_id, _) =
                self.new_buffer_with_fd(process_ref, length, options, 0, (None, false), &[])?;
            Ok(ref_id)
        })
    }

    fn new_in_heap(
        &self,
        process_ref: u64,
        heap_ref: u32,
        bytes: u64,
        make: impl FnOnce() -> Result<u32, String>,
    ) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        handle.lock()?.heaps.reserve(heap_ref, bytes)?;
        let resource = make();
        let mut proc = handle.lock()?;
        match &resource {
            Ok(ref_id) => {
                proc.heaps.parts.insert(*ref_id, (heap_ref, bytes));
            }
            Err(_) => proc.heaps.release(heap_ref, bytes),
        }
        resource
    }

    /// `makeAliasable`: the heap may give the resource's bytes to others.
    ///
    /// # Errors
    /// Returns an error for an unknown process.
    pub fn make_aliasable(&self, process_ref: u64, resource_ref: u32) -> Result<(), String> {
        self.process(process_ref)?
            .lock()?
            .heaps
            .free_part(resource_ref);
        Ok(())
    }
}
