//! Argument buffers of one guest process: the layouts of its argument encoders, and the addresses
//! and resource IDs that encoders and apps write into them.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;

use super::{ProcessState, VulkanHost};
use crate::wire::{slice_checked, u32_le, u64_le};

const MAGIC: &[u8] = b"MTLPSBIN";
const VERSION: u32 = 2;
/// Bytes of a buffer address, a texture's ID or a sampler's ID.
const HANDLE_BYTES: u64 = 8;
const MAX_DEPTH: u32 = 16;
/// More than any argument buffer can hold, and small enough to calculate with.
const MAX_LENGTH: u64 = 1 << 31;
const MEMBER_IS_ARGUMENT: u32 = 57;
const MEMBER_IS_ARRAY: u32 = 2;
/// The marks that end the description of an argument.
const END_BYTES: usize = 8;

/// What one argument, or an array of them, takes in an argument buffer.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArgumentPlace {
    /// The `[[id(n)]]` of the first element.
    pub(crate) id: u32,
    pub(crate) count: u32,
    pub(crate) offset: u64,
    pub(crate) stride: u64,
}

/// `encodedLength` and `alignment` of an argument encoder, and where its arguments go.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct ArgumentLayout {
    pub(crate) length: u64,
    pub(crate) alignment: u64,
    pub(crate) places: Vec<ArgumentPlace>,
}

struct Description<'a> {
    bytes: &'a [u8],
    at: usize,
}

struct ArgumentType {
    size: u64,
    alignment: u64,
}

impl Description<'_> {
    fn word(&mut self) -> Result<u32, String> {
        let word = u32_le(self.bytes, self.at)?;
        self.at += 4;
        Ok(word)
    }

    fn skip_words(&mut self, count: usize) -> Result<(), String> {
        self.skip(count * 4)
    }

    fn skip(&mut self, count: usize) -> Result<(), String> {
        let end = self.at + count;
        slice_checked(self.bytes, self.at, end, "argument description")?;
        self.at = end;
        Ok(())
    }

    fn skip_name(&mut self) -> Result<(), String> {
        let rest = self.bytes.get(self.at..).unwrap_or_default();
        let length = rest
            .iter()
            .position(|byte| *byte == 0)
            .ok_or("argument description: a name without an end")?;
        self.skip(length + 1)
    }

    /// The members of a struct. A pointer to a struct describes that struct in its place.
    fn members(&mut self, depth: u32) -> Result<Vec<(ArgumentPlace, u64)>, String> {
        if depth > MAX_DEPTH {
            return Err("argument description: too many nested structs".to_owned());
        }
        let count = self.word()?;
        let mut members = Vec::new();
        for _ in 0..count {
            members.push(self.member(depth)?);
        }
        Ok(members)
    }

    /// One member, and the alignment of its elements.
    fn member(&mut self, depth: u32) -> Result<(ArgumentPlace, u64), String> {
        self.skip_name()?;
        let offset = u64::from(self.word()?);
        let id = self.word()?;
        let kind = self.word()?;
        self.skip_words(2)?;
        let array = match kind {
            MEMBER_IS_ARGUMENT => None,
            MEMBER_IS_ARRAY => {
                let count = self.word()?;
                let element = self.word()?;
                let stride = u64::from(self.word()?);
                if element != MEMBER_IS_ARGUMENT {
                    return Err(format!(
                        "argument {id} is an array of elements of type {element}"
                    ));
                }
                self.skip_words(3)?;
                Some((count, stride))
            }
            other => return Err(format!("argument {id} has the member type {other}")),
        };
        self.skip_words(1)?;
        self.skip_name()?;
        let binding = self.word()?;
        self.skip_words(1)?;
        let length = self.word()?;
        let ty = self.argument_type(id, binding, depth)?;
        self.skip(END_BYTES)?;
        let stride = ty.size.next_multiple_of(ty.alignment);
        let (count, stride) = array.unwrap_or((length, stride));
        let place = ArgumentPlace {
            id,
            count,
            offset,
            stride,
        };
        Ok((place, ty.alignment))
    }

    fn argument_type(&mut self, id: u32, binding: u32, depth: u32) -> Result<ArgumentType, String> {
        const HANDLE: ArgumentType = ArgumentType {
            size: HANDLE_BYTES,
            alignment: HANDLE_BYTES,
        };
        match binding & 0xf {
            1 | 2 => {
                self.skip_words(5)?;
                if self.word()? != 0 {
                    self.members(depth + 1)?;
                }
                Ok(HANDLE)
            }
            4 => {
                self.skip_words(3)?;
                Ok(HANDLE)
            }
            5 => {
                self.skip_words(1)?;
                Ok(HANDLE)
            }
            8 => {
                self.skip_words(3)?;
                let alignment = u64::from(self.word()?);
                let size = u64::from(self.word()?);
                if !alignment.is_power_of_two() || self.word()? != 0 {
                    return Err(format!("argument {id} is a constant of an unknown type"));
                }
                Ok(ArgumentType { size, alignment })
            }
            _ => Err(format!("argument {id} has the unknown kind {binding:#x}")),
        }
    }
}

impl ArgumentLayout {
    /// Read the description that the app's driver sends for a new argument encoder.
    pub(crate) fn parse(bytes: &[u8]) -> Result<Self, String> {
        let mut description = Description { bytes, at: 0 };
        if bytes.get(..MAGIC.len()) != Some(MAGIC) {
            return Err("argument description: unknown format".to_owned());
        }
        description.skip(MAGIC.len())?;
        let version = description.word()?;
        if version != VERSION {
            return Err(format!("argument description: unknown version {version}"));
        }
        description.skip_words(1)?;
        let members = description.members(0)?;
        let mut end = 0u64;
        let mut alignment = 1u64;
        for (place, member_alignment) in &members {
            let past = u64::from(place.count)
                .checked_mul(place.stride)
                .and_then(|bytes| bytes.checked_add(place.offset))
                .filter(|past| *past <= MAX_LENGTH)
                .ok_or_else(|| format!("argument {} ends too far away", place.id))?;
            end = end.max(past);
            alignment = alignment.max(*member_alignment);
        }
        Ok(Self {
            length: end.next_multiple_of(alignment),
            alignment,
            places: members.into_iter().map(|(place, _)| place).collect(),
        })
    }
}

impl ArgumentLayout {
    /// Where the argument with this index goes. The last one wins, as in Metal.
    fn offset_of(&self, index: u64) -> Option<u64> {
        self.places.iter().rev().find_map(|place| {
            let element = index.checked_sub(u64::from(place.id))?;
            (element < u64::from(place.count)).then(|| place.offset + element * place.stride)
        })
    }
}

struct ArgumentEncoder {
    layout: Arc<ArgumentLayout>,
    /// The argument buffer, and where the arguments start in it.
    target: Option<(u32, u64)>,
}

impl ArgumentEncoder {
    fn offset_of(&self, index: u64) -> Result<u64, String> {
        self.layout
            .offset_of(index)
            .ok_or_else(|| format!("the argument encoder has no argument {index}"))
    }
}

/// Argument encoders, and the buffers whose address the app has seen.
#[derive(Default)]
pub(crate) struct ProcessArguments {
    layouts: BTreeMap<u32, Arc<ArgumentLayout>>,
    encoders: BTreeMap<u32, ArgumentEncoder>,
    addressed: BTreeSet<u32>,
}

impl ProcessArguments {
    fn encoder(&self, encoder_ref: u32) -> Result<&ArgumentEncoder, String> {
        self.encoders
            .get(&encoder_ref)
            .ok_or_else(|| format!("unknown argument encoder ref {encoder_ref}"))
    }

    /// Whether an argument buffer may hold the buffer's address, so that its memory has to stay.
    pub(crate) fn is_addressed(&self, buffer_ref: u32) -> bool {
        self.addressed.contains(&buffer_ref)
    }

    pub(crate) fn forget_buffer(&mut self, buffer_ref: u32) {
        self.addressed.remove(&buffer_ref);
    }

    /// Forget a layout or an encoder. Encoders keep the layout they were made with.
    pub(crate) fn remove(&mut self, is_layout: bool, object_ref: u32) -> bool {
        if is_layout {
            self.layouts.remove(&object_ref).is_some()
        } else {
            self.encoders.remove(&object_ref).is_some()
        }
    }
}

/// The kinds of a request that sets arguments.
const SET_ARGUMENT_BUFFER: u8 = 0;
const SET_BUFFERS: u8 = 1;
const SET_TEXTURES: u8 = 2;
const SET_SAMPLERS: u8 = 3;
/// Kind, first index and count, padded to a word.
const SET_HEADER_BYTES: usize = 20;
/// The ref and the offset of a buffer.
const BUFFER_BYTES: usize = 12;

fn gpu_address(proc: &mut ProcessState, buffer_ref: u32) -> Result<u64, String> {
    let hosted = proc
        .buffers
        .get(&buffer_ref)
        .ok_or_else(|| format!("unknown buffer ref {buffer_ref}"))?;
    let address = hosted.buffer.gpu_address();
    proc.arguments.addressed.insert(buffer_ref);
    Ok(address)
}

fn gpu_resource_id(proc: &ProcessState, object_ref: u32) -> Result<u64, String> {
    if let Some(hosted) = proc.textures.get(&object_ref) {
        return Ok(hosted.texture.gpu_resource_id().to_bits());
    }
    proc.samplers
        .get(&object_ref)
        .map(|hosted| hosted.sampler.gpu_resource_id().to_bits())
        .ok_or_else(|| format!("unknown texture or sampler ref {object_ref}"))
}

/// The value of argument `position` of a request, 0 for nil.
fn argument_value(
    proc: &mut ProcessState,
    kind: u8,
    values: &[u8],
    position: usize,
) -> Result<u64, String> {
    if kind == SET_BUFFERS {
        let at = position * BUFFER_BYTES;
        let (buffer_ref, offset) = (u32_le(values, at)?, u64_le(values, at + 4)?);
        if buffer_ref == 0 {
            return Ok(0);
        }
        return gpu_address(proc, buffer_ref)?
            .checked_add(offset)
            .ok_or_else(|| format!("offset {offset} of buffer {buffer_ref} is too large"));
    }
    match u32_le(values, position * 4)? {
        0 => Ok(0),
        object_ref => gpu_resource_id(proc, object_ref),
    }
}

impl VulkanHost {
    /// Keep the layout that a description states. Returns its ref.
    ///
    /// # Errors
    /// Returns an error for an unknown process or an unreadable description.
    pub fn new_argument_layout(&self, process_ref: u64, description: &[u8]) -> Result<u32, String> {
        let handle = self.process(process_ref)?;
        let layout = Arc::new(ArgumentLayout::parse(description)?);
        let mut proc = handle.lock()?;
        let ref_id = proc.alloc_ref()?;
        proc.arguments.layouts.insert(ref_id, layout);
        Ok(ref_id)
    }

    /// Make an argument encoder. Returns its ref, encoded length and alignment.
    ///
    /// # Errors
    /// Returns an error for an unknown process or layout.
    pub fn new_argument_encoder(
        &self,
        process_ref: u64,
        layout_ref: u32,
    ) -> Result<(u32, u64, u64), String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let layout = proc
            .arguments
            .layouts
            .get(&layout_ref)
            .map(Arc::clone)
            .ok_or_else(|| format!("unknown argument layout ref {layout_ref}"))?;
        let ref_id = proc.alloc_ref()?;
        let answer = (ref_id, layout.length, layout.alignment);
        let encoder = ArgumentEncoder {
            layout,
            target: None,
        };
        proc.arguments.encoders.insert(ref_id, encoder);
        Ok(answer)
    }

    /// `setArgumentBuffer:offset:`, `setBuffers:offsets:withRange:`, `setTextures:withRange:` and
    /// `setSamplerStates:withRange:`, as the app's driver sends them.
    ///
    /// # Errors
    /// Returns an error for an unknown object, an index the encoder does not have, or an argument
    /// that does not fit in the argument buffer.
    pub fn set_arguments(
        &self,
        process_ref: u64,
        encoder_ref: u32,
        request: &[u8],
    ) -> Result<(), String> {
        let handle = self.process(process_ref)?;
        let mut proc = handle.lock()?;
        let kind = *request.first().ok_or("an empty request for arguments")?;
        let first = u64_le(request, 1)?;
        let count = u64_le(request, 9)?;
        let values = request.get(SET_HEADER_BYTES..).unwrap_or_default();
        match kind {
            SET_ARGUMENT_BUFFER => {
                let buffer = (u32_le(values, 0)?, u64_le(values, 4)?);
                let encoder = proc
                    .arguments
                    .encoders
                    .get_mut(&encoder_ref)
                    .ok_or_else(|| format!("unknown argument encoder ref {encoder_ref}"))?;
                encoder.target = (buffer.0 != 0).then_some(buffer);
                return Ok(());
            }
            SET_BUFFERS | SET_TEXTURES | SET_SAMPLERS => {}
            other => return Err(format!("unknown kind of argument {other}")),
        }
        let encoder = proc.arguments.encoder(encoder_ref)?;
        let layout = Arc::clone(&encoder.layout);
        let (target, start) = encoder
            .target
            .ok_or("the argument encoder has no argument buffer")?;
        // Every element takes at least a ref, so `u32_le` ends a loop over a false count.
        let count = usize::try_from(count).map_err(|_| "too many arguments".to_owned())?;
        for position in 0..count {
            let index = first
                .checked_add(position as u64)
                .ok_or("the argument index is too large")?;
            let offset = layout
                .offset_of(index)
                .ok_or_else(|| format!("the argument encoder has no argument {index}"))?;
            let value = argument_value(&mut proc, kind, values, position)?;
            proc.buffers
                .get_mut(&target)
                .ok_or_else(|| format!("unknown buffer ref {target}"))?
                .write_from_guest(start.saturating_add(offset), &value.to_le_bytes())?;
        }
        Ok(())
    }

    /// `constantDataAtIndex:`: where the constant is, from the start of the argument buffer.
    ///
    /// # Errors
    /// Returns an error for an unknown encoder, another buffer or an unknown index.
    pub fn constant_data_offset(
        &self,
        process_ref: u64,
        encoder_ref: u32,
        buffer_ref: u32,
        index: u64,
    ) -> Result<u64, String> {
        let handle = self.process(process_ref)?;
        let proc = handle.lock()?;
        let encoder = proc.arguments.encoder(encoder_ref)?;
        let offset = encoder.offset_of(index)?;
        match encoder.target {
            Some((target, start)) if target == buffer_ref => start
                .checked_add(offset)
                .ok_or_else(|| format!("the offset of argument {index} is too large")),
            _ => Err(format!("buffer {buffer_ref} is not the argument buffer")),
        }
    }

    /// `gpuAddress` of a buffer.
    ///
    /// # Errors
    /// Returns an error for an unknown process or buffer.
    pub fn gpu_address(&self, process_ref: u64, buffer_ref: u32) -> Result<u64, String> {
        gpu_address(&mut *self.process(process_ref)?.lock()?, buffer_ref)
    }

    /// `gpuResourceID` of a texture or a sampler.
    ///
    /// # Errors
    /// Returns an error for an unknown process or object.
    pub fn gpu_resource_id(&self, process_ref: u64, object_ref: u32) -> Result<u64, String> {
        gpu_resource_id(&*self.process(process_ref)?.lock()?, object_ref)
    }
}

#[cfg(test)]
mod tests {
    use super::{ArgumentLayout, ArgumentPlace};

    fn words(values: &[u32]) -> Vec<u8> {
        values
            .iter()
            .flat_map(|value| value.to_le_bytes())
            .collect()
    }

    fn description(members: &[Vec<u8>]) -> Vec<u8> {
        let count = u32::try_from(members.len()).expect("count");
        [
            b"MTLPSBIN".to_vec(),
            words(&[2, 1, count]),
            members.concat(),
        ]
        .concat()
    }

    fn named(name: &str) -> Vec<u8> {
        [name.as_bytes(), &[0]].concat()
    }

    fn end() -> Vec<u8> {
        vec![0xff; 8]
    }

    /// A member as recorded: offset and id, binding kind and array length, and the type's words.
    fn member(name: &str, [offset, id]: [u32; 2], [kind, count]: [u32; 2], ty: &[u32]) -> Vec<u8> {
        [
            named(name),
            words(&[offset, id, 57, 0, 0, 1]),
            named(name),
            words(&[kind, id, count]),
            words(ty),
            end(),
        ]
        .concat()
    }

    fn place(id: u32, count: u32, offset: u64, stride: u64) -> ArgumentPlace {
        ArgumentPlace {
            id,
            count,
            offset,
            stride,
        }
    }

    #[test]
    fn a_struct_with_every_kind_has_the_places_the_shader_reads() {
        let x = member("x", [0, 0], [0x222, 1], &[3, 0, 0, 4, 4, 0]);
        let y = member("y", [8, 1], [0x201, 1], &[3, 0, 0, 256, 4, 0]);
        let nested = [words(&[1, 0, 0, 256, 16, 2, 2]), x, y].concat();
        let pointer_to_struct = [
            named("in"),
            words(&[64, 7, 57, 0, 0, 1]),
            named("in"),
            words(&[0x201, 7, 1]),
            nested,
            end(),
        ]
        .concat();
        let bytes = description(&[
            member("b0", [0, 0], [0x222, 1], &[3, 0, 0, 4, 4, 0]),
            member("t", [16, 2], [0x204, 1], &[0, 2, 0]),
            member("ts", [24, 3], [0x204, 2], &[0, 2, 0]),
            member("s", [40, 5], [0x205, 1], &[0]),
            member("k", [48, 6], [0x208, 1], &[6, 0, 0, 16, 16, 0]),
            pointer_to_struct,
            member("ss", [72, 8], [0x205, 2], &[0]),
        ]);
        let layout = ArgumentLayout::parse(&bytes).expect("layout");
        assert_eq!((layout.length, layout.alignment), (96, 16));
        assert_eq!(
            layout.places,
            [
                place(0, 1, 0, 8),
                place(2, 1, 16, 8),
                place(3, 2, 24, 8),
                place(5, 1, 40, 8),
                place(6, 1, 48, 16),
                place(7, 1, 64, 8),
                place(8, 2, 72, 8),
            ]
        );
        for length in 0..bytes.len() {
            assert!(
                ArgumentLayout::parse(&bytes[..length]).is_err(),
                "cut at {length}"
            );
        }
    }

    #[test]
    fn descriptors_state_an_array_with_its_stride() {
        let array = [
            named(""),
            words(&[8, 5, 2, 0, 0, 3, 57, 8, 0, 0, 0, 1]),
            named(""),
            words(&[0x224, 5, 1, 0, 5, 0]),
            end(),
        ]
        .concat();
        let bytes = description(&[
            member("", [0, 1], [0x202, 1], &[0, 0, 0, 1, 0, 0]),
            array,
            member("", [64, 13], [0x208, 1], &[5, 0, 0, 16, 16, 0]),
        ]);
        let layout = ArgumentLayout::parse(&bytes).expect("layout");
        assert_eq!((layout.length, layout.alignment), (80, 16));
        let offsets = [0, 1, 4, 5, 7, 8, 13, 14].map(|index| layout.offset_of(index));
        assert_eq!(
            offsets,
            [None, Some(0), None, Some(8), Some(24), None, Some(64), None]
        );
        assert_eq!(layout.places[1], place(5, 3, 8, 8));
    }

    #[test]
    fn a_plain_buffer_has_no_arguments() {
        let layout = ArgumentLayout::parse(&description(&[])).expect("layout");
        assert_eq!((layout.length, layout.alignment), (0, 1));
        assert_eq!(layout.places, []);
    }

    #[test]
    fn unknown_descriptions_are_refused() {
        let kind = member("a", [0, 0], [0x207, 1], &[0]);
        assert!(ArgumentLayout::parse(&description(&[kind])).is_err());
        let alignment = member("a", [0, 0], [0x208, 1], &[6, 0, 0, 0, 16, 0]);
        assert!(ArgumentLayout::parse(&description(&[alignment])).is_err());
        let long = member(
            "a",
            [0, 0],
            [0x208, u32::MAX],
            &[6, 0, 0, 1 << 31, u32::MAX, 0],
        );
        assert!(ArgumentLayout::parse(&description(&[long])).is_err());
        let mut version = description(&[]);
        version[8] = 3;
        assert!(ArgumentLayout::parse(&version).is_err());
        assert!(ArgumentLayout::parse(b"").is_err());
        let mut deep = words(&[0]);
        for _ in 0..40 {
            deep = [
                words(&[1]),
                named("p"),
                words(&[0, 0, 57, 0, 0, 1]),
                named("p"),
                words(&[0x201, 0, 1, 1, 0, 0, 256, 8, 1]),
                deep,
                end(),
            ]
            .concat();
        }
        let deep = [b"MTLPSBIN".to_vec(), words(&[2, 1]), deep].concat();
        let refused = ArgumentLayout::parse(&deep).expect_err("too deep");
        assert!(refused.contains("too many nested"), "{refused}");
    }
}
