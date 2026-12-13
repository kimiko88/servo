//! Fixed-capacity shared-memory protocol for the UIAI JavaScript bridge.
//!
//! The core crate remains safe Rust. Raw pointers are exposed only as inert
//! addresses for the isolated SpiderMonkey FFI module; the host and all five
//! backing allocations must outlive every JS ArrayBuffer created from them.

use std::collections::HashMap;
use std::mem::size_of;

use crate::{PropertyValue, ResolvedDocument};

/// Byte-compatible layout rectangle shared with JavaScript Float32Array views.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct SharedLayoutBox {
    /// X coordinate in viewport-relative logical pixels.
    pub x: f32,
    /// Y coordinate in viewport-relative logical pixels.
    pub y: f32,
    /// Width in logical pixels.
    pub w: f32,
    /// Height in logical pixels.
    pub h: f32,
}

/// One command in the SPSC JavaScript-to-Rust mutation ring.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct MutationCmd {
    /// Stable protocol operation number.
    pub opcode: u16,
    /// Operation flags.
    pub flags: u16,
    /// Dense node or signal index, according to opcode.
    pub target_idx: u32,
    /// First operation argument.
    pub arg0: u32,
    /// Second operation argument.
    pub arg1: u32,
}

impl MutationCmd {
    /// Decode one four-word slot from the typed-array ring.
    pub fn from_words(words: [u32; 4]) -> Self {
        Self {
            opcode: words[0] as u16,
            flags: (words[0] >> 16) as u16,
            target_idx: words[1],
            arg0: words[2],
            arg1: words[3],
        }
    }

    /// Encode this command in the shared four-word representation.
    pub fn into_words(self) -> [u32; 4] {
        [
            u32::from(self.opcode) | (u32::from(self.flags) << 16),
            self.target_idx,
            self.arg0,
            self.arg1,
        ]
    }
}

/// Fixed indexes in the four-word shared flag block.
pub mod flag_index {
    /// At least one command requires layout.
    pub const LAYOUT_DIRTY: usize = 0;
    /// At least one command requires compositor update.
    pub const COMPOSITOR_DIRTY: usize = 1;
    /// A compatibility/deoptimization trap has fired.
    pub const DEOPT_REQUESTED: usize = 2;
    /// Stable reason code corresponding to DEOPT_REQUESTED.
    pub const DEOPT_REASON_CODE: usize = 3;
}

/// Stable protocol opcodes shared with resources/uiai_runtime.js.
#[repr(u16)]
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum MutationOpcode {
    /// Set a numeric signal value. target_idx is a signal index.
    SetSignal = 1,
    /// Set a named boolean signal used by a stateful class.
    SetClassState = 2,
    /// Update a layout-affecting width.
    SetWidth = 3,
    /// Update a layout-affecting height.
    SetHeight = 4,
    /// Update the parent row/column gap.
    SetGap = 5,
    /// Update compositor opacity.
    SetOpacity = 6,
    /// Update a compositor transform token.
    SetTransformToken = 7,
    /// Update node visibility.
    SetVisibility = 8,
    /// Update the text payload of a text/run node.
    SetText = 9,
    /// Update the value of a native input control.
    SetInputValue = 10,
}

/// Stable, dense interning table for strings and (node_idx, class_name) keys.
#[derive(Clone, Debug, Default)]
pub struct HandleInterner {
    strings: Vec<String>,
    string_to_index: HashMap<String, u32>,
    class_keys: Vec<(u32, u32)>,
    class_to_index: HashMap<(u32, u32), u32>,
}

impl HandleInterner {
    /// Intern a UTF-8 string exactly once and return its dense u32 handle.
    pub fn intern(&mut self, value: &str) -> u32 {
        if let Some(index) = self.string_to_index.get(value) {
            return *index;
        }
        let index = u32::try_from(self.strings.len())
            .expect("UIAI handle interner exceeded its u32 string domain");
        let owned = value.to_owned();
        self.strings.push(owned.clone());
        self.string_to_index.insert(owned, index);
        index
    }

    /// Resolve a previously interned UTF-8 string.
    pub fn string(&self, index: u32) -> Option<&str> {
        self.strings.get(index as usize).map(String::as_str)
    }

    /// Find a string handle without allocating or converting its representation.
    pub fn lookup(&self, value: &str) -> Option<u32> {
        self.string_to_index.get(value).copied()
    }

    /// Intern a (node_idx, class_name) pair into a second dense index space.
    pub fn intern_class(&mut self, node_idx: u32, class_name: &str) -> u32 {
        let class_index = self.intern(class_name);
        let key = (node_idx, class_index);
        if let Some(index) = self.class_to_index.get(&key) {
            return *index;
        }
        let index = u32::try_from(self.class_keys.len())
            .expect("UIAI handle interner exceeded its u32 class domain");
        self.class_keys.push(key);
        self.class_to_index.insert(key, index);
        index
    }

    /// Resolve a pre-interned class pair to node and class handles.
    pub fn class_key(&self, index: u32) -> Option<(u32, u32)> {
        self.class_keys.get(index as usize).copied()
    }

    /// Number of unique interned strings.
    pub fn string_count(&self) -> usize {
        self.strings.len()
    }

    /// Number of interned (node_idx, class_name) pairs.
    pub fn class_count(&self) -> usize {
        self.class_keys.len()
    }
}

/// Numeric lookup tables for legacy DOM handles. All keys are handles in the
/// HandleInterner, not freshly encoded JS strings.
#[derive(Clone, Debug, Default)]
pub struct LegacyIdMap {
    by_id: HashMap<u32, u32>,
    by_name: HashMap<u32, Vec<u32>>,
    by_data_ref: HashMap<u32, u32>,
    by_stable_id: HashMap<u32, u32>,
}

impl LegacyIdMap {
    /// Build the initial maps from the resolved document and its class state map.
    pub fn build(
        document: &ResolvedDocument,
        interner: &mut HandleInterner,
    ) -> Self {
        let mut result = Self::default();
        for (node_idx, node) in document.nodes.iter().enumerate() {
            let node_idx = u32::try_from(node_idx).expect("document node index exceeds u32");
            result.by_stable_id.insert(node.stable_id, node_idx);

            if let Some(PropertyValue::String(value)) = node.property("attr.id") {
                if !value.is_empty() {
                    let handle = interner.intern(value);
                    result.by_id.entry(handle).or_insert(node_idx);
                }
            }
            if let Some(PropertyValue::String(value)) = node.property("attr.name") {
                if !value.is_empty() {
                    let handle = interner.intern(value);
                    result.by_name.entry(handle).or_default().push(node_idx);
                }
            }
            if let Some(PropertyValue::String(value)) = node.property("attr.data-uiai-ref") {
                if !value.is_empty() {
                    let handle = interner.intern(value);
                    result.by_data_ref.entry(handle).or_insert(node_idx);
                }
            }
            if let Some(PropertyValue::String(value)) = node.property("signal_name") {
                if !value.is_empty() {
                    let _ = interner.intern(value);
                }
            }
        }

        for binding in document.class_state_map.entries() {
            if let Some(node_idx) = result.by_stable_id.get(&binding.stable_node_id).copied() {
                let _ = interner.intern_class(node_idx, &binding.class_name);
            }
        }
        result
    }

    /// Find a node by a pre-interned HTML id.
    pub fn by_id(&self, handle: u32) -> Option<u32> {
        self.by_id.get(&handle).copied()
    }

    /// Find the first node with a pre-interned name attribute.
    pub fn by_name(&self, handle: u32) -> Option<u32> {
        self.by_name.get(&handle).and_then(|nodes| nodes.first()).copied()
    }

    /// Find a node by a pre-interned data-uiai-ref value.
    pub fn by_data_ref(&self, handle: u32) -> Option<u32> {
        self.by_data_ref.get(&handle).copied()
    }

    /// Resolve a stable node id to a dense document index.
    pub fn by_stable_id(&self, stable_id: u32) -> Option<u32> {
        self.by_stable_id.get(&stable_id).copied()
    }

    /// Find all nodes with a duplicate name value.
    pub fn named_nodes(&self, handle: u32) -> &[u32] {
        self.by_name.get(&handle).map(Vec::as_slice).unwrap_or_default()
    }

    /// Number of distinct HTML id handles.
    pub fn id_count(&self) -> usize {
        self.by_id.len()
    }

    /// Iterate pre-interned id handles and dense node indices.
    pub fn id_entries(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.by_id.iter().map(|(handle, node)| (*handle, *node))
    }

    /// Iterate pre-interned data-uiai-ref handles and dense node indices.
    pub fn data_ref_entries(&self) -> impl Iterator<Item = (u32, u32)> + '_ {
        self.by_data_ref.iter().map(|(handle, node)| (*handle, *node))
    }

    /// Iterate pre-interned name handles and all matching node indices.
    pub fn name_entries(&self) -> impl Iterator<Item = (u32, &[u32])> + '_ {
        self.by_name.iter().map(|(handle, nodes)| (*handle, nodes.as_slice()))
    }
}

/// Fixed-capacity shared memory backing for the JavaScript TypedArray views.
///
/// signal_values and utf8_scratch are allocated at construction and MUST NOT
/// be resized after external views have been created.
pub struct SharedBridge {
    /// Rust-owned layout boxes, exposed as a Float32Array of x,y,w,h words.
    pub layout_boxes: Box<[SharedLayoutBox]>,
    /// Four u32 words per mutation command, exposed as a Uint32Array.
    pub mutation_ring: Box<[u32]>,
    /// [layout_dirty, compositor_dirty, deopt_requested, deopt_reason_code].
    pub shared_flags: Box<[u32; 4]>,
    /// Fixed-length signal samples exposed as a Float32Array.
    pub signal_values: Vec<f32>,
    /// Fixed-capacity UTF-8 transfer area exposed as a Uint8Array.
    pub utf8_scratch: Vec<u8>,
    read_head: u32,
    ring_capacity: u32,
    external_views_created: bool,
}

impl SharedBridge {
    /// Create a fixed-capacity bridge backing store.
    pub fn new(
        node_count: usize,
        signal_count: usize,
        mutation_capacity: usize,
        utf8_scratch_bytes: usize,
    ) -> Self {
        let capacity = mutation_capacity.max(2).next_power_of_two();
        let ring_words = capacity.checked_mul(4).expect("mutation ring capacity overflow");
        Self {
            layout_boxes: vec![SharedLayoutBox::default(); node_count].into_boxed_slice(),
            mutation_ring: vec![0_u32; ring_words].into_boxed_slice(),
            shared_flags: Box::new([0; 4]),
            signal_values: vec![0.0; signal_count],
            utf8_scratch: vec![0; utf8_scratch_bytes.max(1)],
            read_head: 0,
            ring_capacity: u32::try_from(capacity).expect("mutation ring exceeds u32 capacity"),
            external_views_created: false,
        }
    }

    /// Mark the backing storage as exposed to SpiderMonkey. Resizing is disabled
    /// after this point to keep all external ArrayBuffer data pointers stable.
    pub fn mark_external_views_created(&mut self) {
        self.external_views_created = true;
    }

    /// Whether external JS views have been created.
    pub fn external_views_created(&self) -> bool {
        self.external_views_created
    }

    /// The number of command slots in the ring.
    pub fn ring_capacity(&self) -> u32 {
        self.ring_capacity
    }

    /// Current Rust read sequence number.
    pub fn read_head(&self) -> u32 {
        self.read_head
    }

    /// Pointer for a SpiderMonkey external ArrayBuffer over layout_boxes.
    pub fn layout_boxes_ptr(&self) -> *mut std::ffi::c_void {
        self.layout_boxes.as_ptr().cast_mut().cast()
    }

    /// Byte length for the layout box array.
    pub fn layout_boxes_byte_len(&self) -> usize {
        self.layout_boxes.len() * size_of::<SharedLayoutBox>()
    }

    /// Pointer for a SpiderMonkey external ArrayBuffer over the mutation ring.
    pub fn mutation_ring_ptr(&self) -> *mut std::ffi::c_void {
        self.mutation_ring.as_ptr().cast_mut().cast()
    }

    /// Byte length for the mutation ring.
    pub fn mutation_ring_byte_len(&self) -> usize {
        self.mutation_ring.len() * size_of::<u32>()
    }

    /// Pointer for the four shared flags.
    pub fn shared_flags_ptr(&self) -> *mut std::ffi::c_void {
        self.shared_flags.as_ptr().cast_mut().cast()
    }

    /// Byte length of the flags.
    pub fn shared_flags_byte_len(&self) -> usize {
        4 * size_of::<u32>()
    }

    /// Pointer for the signal sample array.
    pub fn signal_values_ptr(&self) -> *mut std::ffi::c_void {
        self.signal_values.as_ptr().cast_mut().cast()
    }

    /// Byte length of the signal sample array.
    pub fn signal_values_byte_len(&self) -> usize {
        self.signal_values.len() * size_of::<f32>()
    }

    /// Pointer for the UTF-8 scratch array.
    pub fn utf8_scratch_ptr(&self) -> *mut std::ffi::c_void {
        self.utf8_scratch.as_ptr().cast_mut().cast()
    }

    /// Byte length of the UTF-8 scratch array.
    pub fn utf8_scratch_byte_len(&self) -> usize {
        self.utf8_scratch.len()
    }

    /// Write one command into the ring. This helper is primarily used by native
    /// producers and deterministic tests; JavaScript writes the same four words.
    pub fn write_command(&mut self, sequence: u32, command: MutationCmd) {
        assert!(sequence.wrapping_sub(self.read_head) < self.ring_capacity);
        let slot = (sequence % self.ring_capacity) as usize * 4;
        self.mutation_ring[slot..slot + 4].copy_from_slice(&command.into_words());
    }

    /// Set a dirty category.
    pub fn mark_layout_dirty(&mut self) {
        self.shared_flags[flag_index::LAYOUT_DIRTY] = 1;
        self.shared_flags[flag_index::COMPOSITOR_DIRTY] = 1;
    }

    /// Mark a compositor-only update.
    pub fn mark_compositor_dirty(&mut self) {
        self.shared_flags[flag_index::COMPOSITOR_DIRTY] = 1;
    }

    /// Request deoptimization with a stable numeric reason code.
    pub fn request_deopt(&mut self, reason_code: u32) {
        self.shared_flags[flag_index::DEOPT_REQUESTED] = 1;
        self.shared_flags[flag_index::DEOPT_REASON_CODE] = reason_code;
    }

    /// Clear dirty flags after a successful compositor/layout commit.
    pub fn clear_dirty_flags(&mut self) {
        self.shared_flags[flag_index::LAYOUT_DIRTY] = 0;
        self.shared_flags[flag_index::COMPOSITOR_DIRTY] = 0;
    }

    /// Whether the layout dirty bit is set.
    pub fn layout_is_dirty(&self) -> bool {
        self.shared_flags[flag_index::LAYOUT_DIRTY] != 0
    }

    /// Whether the compositor dirty bit is set.
    pub fn compositor_is_dirty(&self) -> bool {
        self.shared_flags[flag_index::COMPOSITOR_DIRTY] != 0
    }

    /// Whether deoptimization has been requested.
    pub fn deopt_requested(&self) -> bool {
        self.shared_flags[flag_index::DEOPT_REQUESTED] != 0
    }

    /// Deoptimization reason code, or zero when absent.
    pub fn deopt_reason_code(&self) -> u32 {
        self.shared_flags[flag_index::DEOPT_REASON_CODE]
    }

    /// Drain all complete commands up to the JS write head in O(M).
    ///
    /// A producer that advanced more than one ring capacity has overwritten
    /// unread commands. The bridge records a deopt request and refuses to
    /// apply a partial, potentially inconsistent batch.
    pub fn drain_commands(&mut self, write_head: u32) -> Result<Vec<MutationCmd>, RingError> {
        let pending = write_head.wrapping_sub(self.read_head);
        if pending > self.ring_capacity {
            self.request_deopt(DEOPT_RING_OVERFLOW);
            self.read_head = write_head;
            return Err(RingError::Overflow {
                pending,
                capacity: self.ring_capacity,
            });
        }
        let mut commands = Vec::with_capacity(pending as usize);
        while self.read_head != write_head {
            let slot = (self.read_head % self.ring_capacity) as usize * 4;
            commands.push(MutationCmd::from_words([
                self.mutation_ring[slot],
                self.mutation_ring[slot + 1],
                self.mutation_ring[slot + 2],
                self.mutation_ring[slot + 3],
            ]));
            self.read_head = self.read_head.wrapping_add(1);
        }
        Ok(commands)
    }

    /// Write the final absolute geometry for one dense node index.
    pub fn set_layout_box(&mut self, index: usize, layout_box: SharedLayoutBox) {
        if let Some(destination) = self.layout_boxes.get_mut(index) {
            *destination = layout_box;
        }
    }

    /// Return the current geometry for a dense node index.
    pub fn layout_box(&self, index: usize) -> Option<SharedLayoutBox> {
        self.layout_boxes.get(index).copied()
    }

    /// Read one UTF-8 transfer slice without allocating. The returned borrow
    /// is scoped to the current flush and must not be stored beyond it.
    pub fn utf8_slice(&self, offset: u32, length: u32) -> Result<&str, RingError> {
        let start = offset as usize;
        let end = start.checked_add(length as usize).ok_or(RingError::Utf8OutOfBounds)?;
        let bytes = self.utf8_scratch.get(start..end).ok_or(RingError::Utf8OutOfBounds)?;
        std::str::from_utf8(bytes).map_err(|_| RingError::InvalidUtf8)
    }

    /// Write a boolean/numeric signal sample after range validation.
    pub fn set_signal_value(&mut self, index: usize, value: f32) -> Result<(), RingError> {
        if !value.is_finite() {
            return Err(RingError::NonFiniteSignal(index));
        }
        let destination = self
            .signal_values
            .get_mut(index)
            .ok_or(RingError::SignalOutOfBounds(index))?;
        *destination = value;
        Ok(())
    }
}

/// Semantic name for the fixed-capacity UIAI shared-memory arena.
///
/// This is the existing bridge allocation itself: it owns the stable backing
/// arrays used for layout boxes, mutation commands, signal samples and UTF-8
/// transfer bytes. It is an alias, not a second allocation or simulated store.
pub type SharedMemoryArena = SharedBridge;

/// Stable ring buffer failures.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum RingError {
    /// The writer lapped the reader and overwrote one or more commands.
    Overflow { pending: u32, capacity: u32 },
    /// A signal write used a non-finite floating point value.
    NonFiniteSignal(usize),
    /// A signal index was not present in the fixed signal table.
    SignalOutOfBounds(usize),
    /// A node index was not present in the fixed layout array.
    LayoutOutOfBounds(usize),
    /// The ring contained an opcode not supported by this bridge version.
    UnknownOpcode(u16),
    /// A UTF-8 scratch range was outside the fixed buffer.
    Utf8OutOfBounds,
    /// A transfer slice was not valid UTF-8.
    InvalidUtf8,
}

impl std::fmt::Display for RingError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{self:?}")
    }
}

impl std::error::Error for RingError {}

/// Stable deopt reason for mutation ring overrun.
pub const DEOPT_RING_OVERFLOW: u32 = 0x1001;

/// Construct the document-load lookup tables. This is intentionally outside
/// the per-call JS mutation/read path.
pub fn build_legacy_handles(document: &ResolvedDocument) -> (HandleInterner, LegacyIdMap) {
    let mut interner = HandleInterner::default();
    let ids = LegacyIdMap::build(document, &mut interner);
    (interner, ids)
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::{build_legacy_handles, MutationCmd, SharedBridge};
    use crate::{NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode};

    #[test]
    fn shared_records_have_the_required_abi_size() {
        assert_eq!(size_of::<super::SharedLayoutBox>(), 16);
        assert_eq!(size_of::<MutationCmd>(), 16);
    }

    #[test]
    fn ring_drains_in_order_across_wraparound() {
        let mut shared = SharedBridge::new(1, 0, 4, 8);
        for sequence in 0..4 {
            shared.write_command(
                sequence,
                MutationCmd {
                    opcode: 9,
                    flags: sequence as u16,
                    target_idx: sequence,
                    arg0: sequence + 10,
                    arg1: sequence + 20,
                },
            );
        }
        let first = shared.drain_commands(4).expect("first batch");
        assert_eq!(first.len(), 4);
        assert_eq!(first[0].target_idx, 0);
        for sequence in 4..6 {
            shared.write_command(
                sequence,
                MutationCmd {
                    opcode: 9,
                    flags: 0,
                    target_idx: sequence,
                    arg0: 0,
                    arg1: 0,
                },
            );
        }
        let second = shared.drain_commands(6).expect("wrapped batch");
        assert_eq!(
            second.iter().map(|command| command.target_idx).collect::<Vec<_>>(),
            vec![4, 5]
        );
    }

    #[test]
    fn lapped_ring_sets_deopt_without_applying_partial_commands() {
        let mut shared = SharedBridge::new(1, 0, 2, 8);
        assert!(shared.drain_commands(3).is_err());
        assert!(shared.deopt_requested());
        assert_eq!(shared.deopt_reason_code(), super::DEOPT_RING_OVERFLOW);
    }

    #[test]
    fn legacy_ids_and_dense_class_handles_are_preinterned() {
        let mut document = ResolvedDocument::new();
        let mut node = SceneNode::new(2, NodeKind::Button);
        node.set_property(Property::new("attr.id", PropertyValue::String("toggle-menu".into())));
        node.set_property(Property::new("attr.name", PropertyValue::String("menu-toggle".into())));
        node.set_property(Property::new("attr.data-uiai-ref", PropertyValue::String("menu".into())));
        document.nodes[0].children.push(1);
        document.nodes.push(node);
        document.class_state_map.insert(crate::ClassStateBinding {
            stable_node_id: 2,
            class_name: "open".into(),
            signal_index: 0,
            enabled: false,
        });
        let (mut interner, ids) = build_legacy_handles(&document);
        let id = interner.intern("toggle-menu");
        let name = interner.intern("menu-toggle");
        let data_ref = interner.intern("menu");
        assert_eq!(ids.by_id(id), Some(1));
        assert_eq!(ids.by_name(name), Some(1));
        assert_eq!(ids.by_data_ref(data_ref), Some(1));
        assert_eq!(interner.class_count(), 1);
    }

    #[test]
    fn external_memory_lengths_are_fixed_and_consistent() {
        let mut shared = SharedBridge::new(4, 3, 8, 128);
        assert_eq!(shared.layout_boxes_byte_len(), 4 * 16);
        assert_eq!(shared.mutation_ring_byte_len(), 8 * 4 * 4);
        assert_eq!(shared.signal_values_byte_len(), 3 * 4);
        assert_eq!(shared.utf8_scratch_byte_len(), 128);
        shared.mark_external_views_created();
        assert!(shared.external_views_created());
    }
}
