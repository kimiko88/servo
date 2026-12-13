//! SGBIN v1.1 writer and validating zero-copy reader.
//!
//! Scalar fields are decoded explicitly as little-endian values. Byte buffers
//! are never reinterpreted as Rust structures and no unchecked pointer operation
//! is used.

use std::collections::{HashMap, HashSet};
use std::sync::Arc;

use memmap2::Mmap;

use crate::{ClassStateBinding, NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode, Signal};

/// SGBIN v1.1 header size.
pub const HEADER_BYTES: usize = 64;
/// SGBIN v1.1 node arena record size.
pub const NODE_RECORD_BYTES: usize = 32;
/// SGBIN v1.1 property table record size.
pub const PROP_RECORD_BYTES: usize = 16;
/// SGBIN v1.1 signal table record size.
pub const SIGNAL_RECORD_BYTES: usize = 32;
/// Null node or signal index.
pub const NO_INDEX: u32 = u32::MAX;

const MAGIC: &[u8; 4] = b"SGBN";
const MAJOR: u16 = 1;
const MINOR: u16 = 1;

/// Error returned by SGBIN encoding or validation.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum SgbinError {
    /// Input is shorter than the fixed header.
    TruncatedHeader,
    /// Magic does not identify SGBIN.
    InvalidMagic,
    /// Unsupported major or minor version.
    UnsupportedVersion { major: u16, minor: u16 },
    /// A fixed header field has an invalid value.
    InvalidHeader(&'static str),
    /// An offset, size, or count overflowed.
    Overflow,
    /// A section falls outside the byte buffer.
    OutOfBounds(&'static str),
    /// A section is not aligned or is not in canonical order.
    InvalidSectionLayout(&'static str),
    /// A required padding or reserved byte is non-zero.
    NonZeroReserved(&'static str),
    /// The string table is malformed.
    InvalidStringTable,
    /// A string offset does not point to an entry boundary.
    InvalidStringReference(u32),
    /// The input contains invalid UTF-8.
    InvalidUtf8,
    /// A property value is invalid.
    InvalidPropertyValue { node: u32, property: u32 },
    /// A property key is invalid or duplicated for its node.
    InvalidPropertyKey { node: u32, key: String },
    /// A property range is overlapping, uncovered, or outside the table.
    InvalidPropertyRange,
    /// A property references a missing node or signal.
    InvalidPropertyReference,
    /// A node kind is unknown to this SGBIN version.
    UnknownNodeKind(u16),
    /// A node stable identity is zero or duplicated.
    InvalidStableNodeId(u32),
    /// A node child or sibling reference is malformed.
    InvalidNodeTopology,
    /// An invalid subtree byte count was found.
    InvalidSubtreeSize,
    /// A signal record is malformed.
    InvalidSignal(u32),
    /// Signal dependency edges contain a cycle.
    SignalCycle,
    /// The blob includes unparsed trailing bytes.
    TrailingBytes,
    /// The in-memory document failed validation.
    InvalidDocument(String),
}

impl std::fmt::Display for SgbinError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for SgbinError {}

/// Write a canonical SGBIN v1.1 snapshot.
pub fn write_sgbin(document: &ResolvedDocument) -> Result<Vec<u8>, SgbinError> {
    document
        .check()
        .map_err(|error| SgbinError::InvalidDocument(error.to_string()))?;

    let node_count = document.nodes.len();
    let signal_count = document.signals.len();
    if node_count == 0 {
        return Err(SgbinError::InvalidHeader("node_count must be non-zero"));
    }

    let mut strings = StringTableBuilder::default();
    let mut encoded_properties = Vec::new();
    let mut prop_ranges = Vec::with_capacity(node_count);

    for node in &document.nodes {
        let start = u32_from(encoded_properties.len())?;
        let mut properties: Vec<_> = node.properties.iter().collect();
        properties.sort_by(|left, right| left.key.cmp(&right.key));
        for property in properties {
            let key_offset = strings.intern(&property.key)?;
            let (value_kind, payload) = encode_value(&property.value, &mut strings)?;
            encoded_properties.push(EncodedProperty {
                key_offset,
                value_kind,
                payload,
            });
        }
        let count = u16::try_from(encoded_properties.len() - start as usize)
            .map_err(|_| SgbinError::Overflow)?;
        prop_ranges.push((start, count));
    }

    let string_table = strings.into_bytes()?;
    let signal_offset = HEADER_BYTES;
    let prop_offset = align_up(
        checked_add(signal_offset, checked_mul(signal_count, SIGNAL_RECORD_BYTES)?)?,
        8,
    )?;
    let string_offset = align_up(
        checked_add(prop_offset, checked_mul(encoded_properties.len(), PROP_RECORD_BYTES)?)?,
        8,
    )?;
    let node_offset = align_up(checked_add(string_offset, string_table.len())?, 8)?;
    let total_bytes = checked_add(node_offset, checked_mul(node_count, NODE_RECORD_BYTES)?)?;
    if total_bytes > u32::MAX as usize {
        return Err(SgbinError::Overflow);
    }

    let mut output = vec![0_u8; total_bytes];
    output[0..4].copy_from_slice(MAGIC);
    put_u16(&mut output, 0x04, MAJOR)?;
    put_u16(&mut output, 0x06, MINOR)?;
    put_u16(&mut output, 0x08, HEADER_BYTES as u16)?;
    output[0x0A] = 1;
    output[0x0B] = 4;
    put_u32(&mut output, 0x0C, 0)?;
    put_u64(&mut output, 0x10, total_bytes as u64)?;
    put_u32(&mut output, 0x18, u32_from(signal_offset)?)?;
    put_u32(&mut output, 0x1C, u32_from(signal_count)?)?;
    put_u32(&mut output, 0x20, u32_from(prop_offset)?)?;
    put_u32(&mut output, 0x24, u32_from(encoded_properties.len())?)?;
    put_u32(&mut output, 0x28, u32_from(string_offset)?)?;
    put_u32(&mut output, 0x2C, u32_from(string_table.len())?)?;
    put_u32(&mut output, 0x30, u32_from(node_offset)?)?;
    put_u32(&mut output, 0x34, u32_from(node_count)?)?;
    put_u32(&mut output, 0x38, u32_from(node_offset)?)?;
    put_u32(&mut output, 0x3C, 0)?;

    for (index, signal) in document.signals.iter().enumerate() {
        let offset = signal_offset + index * SIGNAL_RECORD_BYTES;
        put_u16(&mut output, offset, signal.kind)?;
        put_u16(&mut output, offset + 2, signal.ease_fn)?;
        put_u32(&mut output, offset + 4, signal.source_signal)?;
        put_f32(&mut output, offset + 8, signal.param_a)?;
        put_f32(&mut output, offset + 12, signal.param_b)?;
        put_f32(&mut output, offset + 16, signal.param_c)?;
        put_f32(&mut output, offset + 20, signal.current_value)?;
    }

    for (index, property) in encoded_properties.iter().enumerate() {
        let offset = prop_offset + index * PROP_RECORD_BYTES;
        put_u32(&mut output, offset, property.key_offset)?;
        put_u16(&mut output, offset + 4, property.value_kind)?;
        put_u16(&mut output, offset + 6, 0)?;
        put_u64(&mut output, offset + 8, property.payload)?;
    }

    output[string_offset..string_offset + string_table.len()].copy_from_slice(&string_table);

    let mut subtree_counts = vec![0_usize; node_count];
    for index in (0..node_count).rev() {
        let mut count = 1_usize;
        for child in &document.nodes[index].children {
            count = count
                .checked_add(subtree_counts[*child])
                .ok_or(SgbinError::Overflow)?;
        }
        subtree_counts[index] = count;
    }

    let mut next_sibling = vec![NO_INDEX; node_count];
    for node in &document.nodes {
        for siblings in node.children.windows(2) {
            next_sibling[siblings[0]] = u32::try_from(siblings[1])
                .map_err(|_| SgbinError::Overflow)?;
        }
    }

    for (index, node) in document.nodes.iter().enumerate() {
        let offset = node_offset + index * NODE_RECORD_BYTES;
        put_u16(&mut output, offset, node.kind as u16)?;
        put_u16(&mut output, offset + 2, 0)?;
        put_u32(&mut output, offset + 4, node.stable_id)?;
        put_u32(
            &mut output,
            offset + 8,
            node.children
                .first()
                .map(|child| u32::try_from(*child).unwrap_or(NO_INDEX))
                .unwrap_or(NO_INDEX),
        )?;
        put_u32(&mut output, offset + 12, next_sibling[index])?;
        let subtree_bytes = subtree_counts[index]
            .checked_mul(NODE_RECORD_BYTES)
            .ok_or(SgbinError::Overflow)?;
        put_u32(&mut output, offset + 16, u32_from(subtree_bytes)?)?;
        put_u32(&mut output, offset + 20, prop_ranges[index].0)?;
        put_u16(&mut output, offset + 24, prop_ranges[index].1)?;
        // Reserved bytes +0x1A..+0x20 remain zero.
    }

    Ok(output)
}

#[derive(Clone, Copy)]
struct EncodedProperty {
    key_offset: u32,
    value_kind: u16,
    payload: u64,
}

#[derive(Default)]
struct StringTableBuilder {
    bytes: Vec<u8>,
    offsets: HashMap<String, u32>,
}

impl StringTableBuilder {
    fn intern(&mut self, value: &str) -> Result<u32, SgbinError> {
        if let Some(offset) = self.offsets.get(value) {
            return Ok(*offset);
        }
        let offset = u32_from(self.bytes.len())?;
        let length = u32_from(value.len())?;
        self.bytes.extend_from_slice(&length.to_le_bytes());
        self.bytes.extend_from_slice(value.as_bytes());
        while self.bytes.len() % 4 != 0 {
            self.bytes.push(0);
        }
        self.offsets.insert(value.to_owned(), offset);
        Ok(offset)
    }

    fn into_bytes(self) -> Result<Vec<u8>, SgbinError> {
        u32_from(self.bytes.len())?;
        Ok(self.bytes)
    }
}

fn encode_value(
    value: &PropertyValue,
    strings: &mut StringTableBuilder,
) -> Result<(u16, u64), SgbinError> {
    Ok(match value {
        PropertyValue::Bool(value) => (0, u64::from(*value)),
        PropertyValue::I64(value) => (1, *value as u64),
        PropertyValue::F32(value) => (2, u64::from(value.to_bits())),
        PropertyValue::String(value) => (3, u64::from(strings.intern(value)?)),
        PropertyValue::NodeRef(value) => (4, u64::from(*value)),
        PropertyValue::Null => (5, 0),
        PropertyValue::ColorRGBA8([r, g, b, a]) => {
            (6, u64::from(u32::from_le_bytes([*r, *g, *b, *a])))
        },
        PropertyValue::LengthU(value) => (7, u64::from(value.to_bits())),
        PropertyValue::PercentF32(value) => (8, u64::from(value.to_bits())),
        PropertyValue::DurationMs(value) => (9, u64::from(*value)),
        PropertyValue::AngleRadF32(value) => (10, u64::from(value.to_bits())),
        PropertyValue::GridTrackFrF32(value) => (11, u64::from(value.to_bits())),
        PropertyValue::SignalRef(value) => (12, u64::from(*value)),
    })
}

#[derive(Clone, Debug)]
enum SceneBytes<'a> {
    Borrowed(&'a [u8]),
    Owned(Arc<[u8]>),
    Mapped(Arc<Mmap>),
}

impl SceneBytes<'_> {
    fn as_slice(&self) -> &[u8] {
        match self {
            Self::Borrowed(bytes) => bytes,
            Self::Owned(bytes) => bytes.as_ref(),
            Self::Mapped(bytes) => bytes.as_ref(),
        }
    }
}

/// A validated view of a SGBIN v1.1 buffer. It either borrows an existing
/// mmap/slice or owns an Arc-backed immutable snapshot for persistent hosts.
#[derive(Clone, Debug)]
pub struct SceneGraphView<'a> {
    backing: SceneBytes<'a>,
    signal_offset: usize,
    signal_count: usize,
    prop_offset: usize,
    prop_count: usize,
    node_offset: usize,
    node_count: usize,
    string_offset: usize,
    string_bytes: usize,
}

/// A decoded node header.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub struct NodeRecord {
    /// Registered node kind.
    pub kind: NodeKind,
    /// Stable identity.
    pub stable_node_id: u32,
    /// First child record or None.
    pub first_child_index: Option<u32>,
    /// Next sibling record or None.
    pub next_sibling_index: Option<u32>,
    /// Size of this entire subtree in bytes.
    pub subtree_bytes: u32,
    /// First property record.
    pub prop_start: u32,
    /// Number of property records.
    pub prop_count: u16,
}

/// A typed value view into the original SGBIN buffer.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum SgbinValueRef<'a> {
    /// Boolean.
    Bool(bool),
    /// Signed integer.
    I64(i64),
    /// Finite f32.
    F32(f32),
    /// Borrowed UTF-8 string.
    String(&'a str),
    /// Node record index.
    NodeRef(u32),
    /// Null.
    Null,
    /// RGBA bytes.
    ColorRGBA8([u8; 4]),
    /// Logical length.
    LengthU(f32),
    /// Normalized percentage.
    PercentF32(f32),
    /// Milliseconds.
    DurationMs(u32),
    /// Angle in radians.
    AngleRadF32(f32),
    /// Grid fractional track.
    GridTrackFrF32(f32),
    /// Signal index.
    SignalRef(u32),
}

/// Borrowed view of one validated node; all iterators retain the same backing lifetime.
#[derive(Clone, Copy)]
pub struct NodeView<'view, 'bytes> {
    view: &'view SceneGraphView<'bytes>,
    index: usize,
}

impl<'view, 'bytes> NodeView<'view, 'bytes> {
    pub fn record(&self) -> Result<NodeRecord, SgbinError> {
        self.view.node(self.index)
    }

    pub fn properties(&self) -> Result<PropIter<'view, 'bytes>, SgbinError> {
        let record = self.record()?;
        let start = record.prop_start as usize;
        let end = start.checked_add(record.prop_count as usize).ok_or(SgbinError::Overflow)?;
        Ok(PropIter { view: self.view, next: start, end })
    }

    pub fn children(&self) -> Result<ChildIter<'view, 'bytes>, SgbinError> {
        let record = self.record()?;
        Ok(ChildIter { view: self.view, next: record.first_child_index, visited: 0 })
    }
}

/// Allocation-free iterator over a node's validated property records.
pub struct PropIter<'view, 'bytes> {
    view: &'view SceneGraphView<'bytes>,
    next: usize,
    end: usize,
}

impl<'view, 'bytes> Iterator for PropIter<'view, 'bytes> {
    type Item = Result<(&'view str, SgbinValueRef<'view>), SgbinError>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.next >= self.end {
            return None;
        }
        let index = self.next;
        self.next += 1;
        let result = (|| {
            let offset = self.view.prop_offset
                .checked_add(index.checked_mul(PROP_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
                .ok_or(SgbinError::Overflow)?;
            let key = self.view.string_at(get_u32(self.view.bytes(), offset)?)?;
            let value = self.view.decode_property(index)?;
            Ok((key, value))
        })();
        Some(result)
    }

    fn size_hint(&self) -> (usize, Option<usize>) {
        let remaining = self.end.saturating_sub(self.next);
        (remaining, Some(remaining))
    }
}

impl ExactSizeIterator for PropIter<'_, '_> {}

/// Allocation-free iterator over a node's ordered child indices.
pub struct ChildIter<'view, 'bytes> {
    view: &'view SceneGraphView<'bytes>,
    next: Option<u32>,
    visited: usize,
}

impl Iterator for ChildIter<'_, '_> {
    type Item = Result<u32, SgbinError>;

    fn next(&mut self) -> Option<Self::Item> {
        let index = self.next?;
        if self.visited >= self.view.node_count {
            self.next = None;
            return Some(Err(SgbinError::InvalidNodeTopology));
        }
        self.visited += 1;
        match self.view.node(index as usize) {
            Ok(record) => {
                self.next = record.next_sibling_index;
                Some(Ok(index))
            },
            Err(error) => {
                self.next = None;
                Some(Err(error))
            },
        }
    }
}

impl<'a> SceneGraphView<'a> {
    /// Validate the complete blob, then expose zero-copy borrowed accessors.
    pub fn parse_zero_copy(bytes: &'a [u8]) -> Result<Self, SgbinError> {
        Self::parse_backed(SceneBytes::Borrowed(bytes))
    }

    /// Validate and own an immutable SGBIN snapshot for a long-lived scene host.
    ///
    /// The table contents remain in one Arc allocation; only offsets and string
    /// entry boundaries are indexed by the view. This allows a HybridScene to
    /// safely own its base bytes without a self-referential borrow.
    pub fn parse_owned(bytes: Vec<u8>) -> Result<SceneGraphView<'static>, SgbinError> {
        SceneGraphView::parse_backed(SceneBytes::Owned(Arc::from(bytes)))
    }

    /// Validate an immutable memory-mapped SGBIN snapshot and retain its mapping.
    ///
    /// Mapping must be created by Servo's isolated I/O/FFI boundary; this safe
    /// method only owns the Arc and validates the mapped bytes.
    pub fn parse_mmap_owned(mmap: Arc<Mmap>) -> Result<SceneGraphView<'static>, SgbinError> {
        SceneGraphView::parse_backed(SceneBytes::Mapped(mmap))
    }

    fn parse_backed(backing: SceneBytes<'a>) -> Result<Self, SgbinError> {
        let bytes = backing.as_slice();
        if bytes.len() < HEADER_BYTES {
            return Err(SgbinError::TruncatedHeader);
        }
        if &bytes[0..4] != MAGIC {
            return Err(SgbinError::InvalidMagic);
        }

        let major = get_u16(bytes, 0x04)?;
        let minor = get_u16(bytes, 0x06)?;
        if major != MAJOR || minor != MINOR {
            return Err(SgbinError::UnsupportedVersion { major, minor });
        }
        if get_u16(bytes, 0x08)? as usize != HEADER_BYTES {
            return Err(SgbinError::InvalidHeader("header_bytes"));
        }
        if bytes[0x0A] != 1 || bytes[0x0B] != 4 {
            return Err(SgbinError::InvalidHeader("byte_order or offset_width"));
        }
        if get_u32(bytes, 0x0C)? != 0 || get_u32(bytes, 0x3C)? != 0 {
            return Err(SgbinError::NonZeroReserved("header"));
        }

        let total_bytes = usize::try_from(get_u64(bytes, 0x10)?)
            .map_err(|_| SgbinError::Overflow)?;
        if total_bytes != bytes.len() {
            return Err(if total_bytes < bytes.len() {
                SgbinError::TrailingBytes
            } else {
                SgbinError::OutOfBounds("total_bytes")
            });
        }
        if total_bytes > u32::MAX as usize {
            return Err(SgbinError::Overflow);
        }

        let signal_offset = get_u32(bytes, 0x18)? as usize;
        let signal_count = get_u32(bytes, 0x1C)? as usize;
        let prop_offset = get_u32(bytes, 0x20)? as usize;
        let prop_count = get_u32(bytes, 0x24)? as usize;
        let string_offset = get_u32(bytes, 0x28)? as usize;
        let string_bytes = get_u32(bytes, 0x2C)? as usize;
        let node_offset = get_u32(bytes, 0x30)? as usize;
        let node_count = get_u32(bytes, 0x34)? as usize;
        let root_node_offset = get_u32(bytes, 0x38)? as usize;

        if node_count == 0 || root_node_offset != node_offset {
            return Err(SgbinError::InvalidHeader("node_count or root_node_offset"));
        }
        let expected_prop_offset = align_up(
            checked_add(signal_offset, checked_mul(signal_count, SIGNAL_RECORD_BYTES)?)?,
            8,
        )?;
        let expected_string_offset = align_up(
            checked_add(prop_offset, checked_mul(prop_count, PROP_RECORD_BYTES)?)?,
            8,
        )?;
        let expected_node_offset = align_up(checked_add(string_offset, string_bytes)?, 8)?;
        let expected_total = checked_add(node_offset, checked_mul(node_count, NODE_RECORD_BYTES)?)?;

        if signal_offset != HEADER_BYTES
            || prop_offset != expected_prop_offset
            || string_offset != expected_string_offset
            || node_offset != expected_node_offset
            || expected_total != total_bytes
            || [signal_offset, prop_offset, string_offset, node_offset]
                .iter()
                .any(|offset| offset % 8 != 0)
        {
            return Err(SgbinError::InvalidSectionLayout("section offsets or sizes"));
        }

        checked_region(bytes, signal_offset, checked_mul(signal_count, SIGNAL_RECORD_BYTES)?, "SignalTable")?;
        checked_region(bytes, prop_offset, checked_mul(prop_count, PROP_RECORD_BYTES)?, "PropTable")?;
        checked_region(bytes, string_offset, string_bytes, "StringTable")?;
        checked_region(bytes, node_offset, checked_mul(node_count, NODE_RECORD_BYTES)?, "NodeArena")?;
        verify_zero_padding(bytes, signal_offset + signal_count * SIGNAL_RECORD_BYTES, prop_offset)?;
        verify_zero_padding(bytes, prop_offset + prop_count * PROP_RECORD_BYTES, string_offset)?;
        verify_zero_padding(bytes, string_offset + string_bytes, node_offset)?;

        parse_string_table(bytes, string_offset, string_bytes)?;
        let view = Self {
            backing,
            signal_offset,
            signal_count,
            prop_offset,
            prop_count,
            node_offset,
            node_count,
            string_offset,
            string_bytes,
        };
        view.validate_signals()?;
        view.validate_properties()?;
        view.validate_nodes()?;
        Ok(view)
    }

    /// Parse a read-only memory-mapped SGBIN snapshot without copying its tables.
    pub fn parse_mmap(mmap: &'a memmap2::Mmap) -> Result<Self, SgbinError> {
        Self::parse_zero_copy(mmap.as_ref())
    }

    fn bytes(&self) -> &[u8] {
        self.backing.as_slice()
    }

    /// Number of scene nodes.
    pub fn node_count(&self) -> usize {
        self.node_count
    }

    /// Number of signals.
    pub fn signal_count(&self) -> usize {
        self.signal_count
    }

    /// Number of property records.
    pub fn property_count(&self) -> usize {
        self.prop_count
    }

    /// Return a borrowed iterator view for one validated node.
    pub fn node_view(&self, index: usize) -> Result<NodeView<'_, 'a>, SgbinError> {
        self.node(index)?;
        Ok(NodeView { view: self, index })
    }

    /// Return the decoded node header.
    pub fn node(&self, index: usize) -> Result<NodeRecord, SgbinError> {
        if index >= self.node_count {
            return Err(SgbinError::OutOfBounds("node index"));
        }
        let offset = self.node_offset + index * NODE_RECORD_BYTES;
        Ok(NodeRecord {
            kind: NodeKind::try_from(get_u16(self.bytes(), offset)?)?,
            stable_node_id: get_u32(self.bytes(), offset + 4)?,
            first_child_index: decode_optional_index(get_u32(self.bytes(), offset + 8)?),
            next_sibling_index: decode_optional_index(get_u32(self.bytes(), offset + 12)?),
            subtree_bytes: get_u32(self.bytes(), offset + 16)?,
            prop_start: get_u32(self.bytes(), offset + 20)?,
            prop_count: get_u16(self.bytes(), offset + 24)?,
        })
    }

    /// Return the ordered child indices for a node.
    pub fn children(&self, index: usize) -> Result<Vec<u32>, SgbinError> {
        let node = self.node(index)?;
        let mut children = Vec::new();
        let mut child = node.first_child_index;
        let mut seen = HashSet::new();
        while let Some(child_index) = child {
            if child_index as usize >= self.node_count
                || !seen.insert(child_index)
                || children.len() >= self.node_count
            {
                return Err(SgbinError::InvalidNodeTopology);
            }
            children.push(child_index);
            child = self.node(child_index as usize)?.next_sibling_index;
        }
        Ok(children)
    }

    /// Return the string at a validated StringTable-relative entry offset.
    ///
    /// The table is scanned in place: the validated view retains no heap index,
    /// keeping parse_zero_copy and borrowed payload reads allocation-free.
    pub fn string_at(&self, relative_offset: u32) -> Result<&str, SgbinError> {
        let end = checked_add(self.string_offset, self.string_bytes)?;
        let mut cursor = self.string_offset;
        while cursor < end {
            let relative = u32_from(cursor - self.string_offset)?;
            let length = get_u32(self.bytes(), cursor)? as usize;
            let data_start = checked_add(cursor, 4)?;
            let data_end = checked_add(data_start, length)?;
            if data_end > end {
                return Err(SgbinError::InvalidStringTable);
            }
            if relative == relative_offset {
                let payload = self.bytes().get(data_start..data_end)
                    .ok_or(SgbinError::InvalidStringTable)?;
                return std::str::from_utf8(payload).map_err(|_| SgbinError::InvalidUtf8);
            }
            if relative > relative_offset {
                break;
            }
            cursor = align_up(data_end, 4)?;
        }
        Err(SgbinError::InvalidStringReference(relative_offset))
    }

    /// Alias emphasizing that the returned string borrows the validated payload.
    pub fn payload_str(&self, relative_offset: u32) -> Result<&str, SgbinError> {
        self.string_at(relative_offset)
    }

    /// Return a non-allocating node view over one validated record.
    pub fn node_view(&self, index: usize) -> Result<NodeView<'_, 'a>, SgbinError> {
        self.node(index)?;
        Ok(NodeView { view: self, index })
    }

    /// Read the current sample of one validated signal without constructing a Signal.
    pub fn read_signal_current_f32(&self, index: usize) -> Result<f32, SgbinError> {
        if index >= self.signal_count {
            return Err(SgbinError::OutOfBounds("signal index"));
        }
        let offset = self.signal_offset
            .checked_add(index.checked_mul(SIGNAL_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
            .ok_or(SgbinError::Overflow)?;
        get_f32(self.bytes(), offset + 20)
    }

    /// Decode all properties on a node in canonical key order.
    /// The SGBIN key/value ranges have already been validated.
    pub fn properties(&self, node_index: usize) -> Result<Vec<Property>, SgbinError> {
        let node = self.node(node_index)?;
        let start = node.prop_start as usize;
        let end = start
            .checked_add(node.prop_count as usize)
            .ok_or(SgbinError::Overflow)?;
        let mut properties = Vec::with_capacity(node.prop_count as usize);
        for property_index in start..end {
            let offset = self
                .prop_offset
                .checked_add(property_index.checked_mul(PROP_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
                .ok_or(SgbinError::Overflow)?;
            let key = self.string_at(get_u32(self.bytes(), offset)?)?.to_owned();
            let value = self.decode_property(property_index)?;
            properties.push(Property::new(key, property_value(value)));
        }
        Ok(properties)
    }

    /// Materialize a validated SGBIN into the semantic document model.
    ///
    /// This is used once when opening a persisted snapshot so LegacyIdMap,
    /// ClassStateMap and resource handles are built before any UIAI JS code runs.
    pub fn to_resolved_document(&self) -> Result<ResolvedDocument, SgbinError> {
        let mut document = ResolvedDocument::new();
        document.nodes.clear();
        document.nodes.reserve(self.node_count);
        for index in 0..self.node_count {
            let record = self.node(index)?;
            let mut node = SceneNode::new(record.stable_node_id, record.kind);
            for property in self.properties(index)? {
                node.set_property(property);
            }
            node.children = self.children(index)?
                .into_iter()
                .map(|child| child as usize)
                .collect();
            document.nodes.push(node);
        }

        for index in 0..self.signal_count {
            document.signals.push(self.signal(index)?);
        }

        for node in &document.nodes {
            for property in &node.properties {
                let Some(class_name) = property.key.strip_prefix("state.") else {
                    continue;
                };
                if class_name.contains('.') {
                    continue;
                }
                let PropertyValue::SignalRef(signal_index) = &property.value else {
                    continue;
                };
                let Some(signal) = document.signals.get(*signal_index as usize) else {
                    return Err(SgbinError::OutOfBounds("class state signal"));
                };
                document.class_state_map.insert(ClassStateBinding {
                    stable_node_id: node.stable_id,
                    class_name: class_name.to_owned(),
                    signal_index: *signal_index,
                    enabled: signal.current_value >= 0.5,
                });
            }
        }

        document.check().map_err(|error| SgbinError::InvalidDocument(error.to_string()))?;
        Ok(document)
    }

    /// Read the current value of a signal without allocating or decoding other fields.
    pub fn read_signal_current_f32(&self, index: usize) -> Result<f32, SgbinError> {
        if index >= self.signal_count {
            return Err(SgbinError::OutOfBounds("signal index"));
        }
        let offset = self.signal_offset
            .checked_add(index.checked_mul(SIGNAL_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
            .ok_or(SgbinError::Overflow)?;
        get_f32(self.bytes(), offset + 20)
    }

    /// Return a validated UTF-8 payload by StringTable-relative entry offset.
    pub fn payload_str(&self, relative_offset: u32) -> Result<&str, SgbinError> {
        self.string_at(relative_offset)
    }

    /// Return a validated signal record by dense index.
    pub fn signal(&self, index: usize) -> Result<Signal, SgbinError> {
        if index >= self.signal_count {
            return Err(SgbinError::OutOfBounds("signal index"));
        }
        let offset = self
            .signal_offset
            .checked_add(index.checked_mul(SIGNAL_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
            .ok_or(SgbinError::Overflow)?;
        Ok(Signal {
            kind: get_u16(self.bytes(), offset)?,
            ease_fn: get_u16(self.bytes(), offset + 2)?,
            source_signal: get_u32(self.bytes(), offset + 4)?,
            param_a: get_f32(self.bytes(), offset + 8)?,
            param_b: get_f32(self.bytes(), offset + 12)?,
            param_c: get_f32(self.bytes(), offset + 16)?,
            current_value: get_f32(self.bytes(), offset + 20)?,
        })
    }

    /// Find a property by key and return its typed, borrowed value.
    pub fn property(
        &self,
        node_index: usize,
        key: &str,
    ) -> Result<Option<SgbinValueRef<'_>>, SgbinError> {
        let node = self.node(node_index)?;
        let start = node.prop_start as usize;
        let end = start + node.prop_count as usize;
        for index in start..end {
            let offset = self.prop_offset + index * PROP_RECORD_BYTES;
            if self.string_at(get_u32(self.bytes(), offset)?)? == key {
                return self.decode_property(index).map(Some);
            }
        }
        Ok(None)
    }

    /// Read a numeric layout property.
    pub fn property_f32(&self, node_index: usize, key: &str) -> Result<Option<f32>, SgbinError> {
        Ok(match self.property(node_index, key)? {
            Some(SgbinValueRef::F32(value))
            | Some(SgbinValueRef::LengthU(value))
            | Some(SgbinValueRef::PercentF32(value))
            | Some(SgbinValueRef::AngleRadF32(value))
            | Some(SgbinValueRef::GridTrackFrF32(value)) => Some(value),
            Some(SgbinValueRef::I64(value)) => Some(value as f32),
            Some(SgbinValueRef::DurationMs(value)) => Some(value as f32),
            _ => None,
        })
    }

    /// Read a borrowed string property.
    pub fn property_str(
        &self,
        node_index: usize,
        key: &str,
    ) -> Result<Option<&str>, SgbinError> {
        Ok(match self.property(node_index, key)? {
            Some(SgbinValueRef::String(value)) => Some(value),
            _ => None,
        })
    }

    fn decode_property(&self, index: usize) -> Result<SgbinValueRef<'_>, SgbinError> {
        if index >= self.prop_count {
            return Err(SgbinError::OutOfBounds("property index"));
        }
        let offset = self.prop_offset + index * PROP_RECORD_BYTES;
        let kind = get_u16(self.bytes(), offset + 4)?;
        let payload = get_u64(self.bytes(), offset + 8)?;
        let low = payload as u32;
        Ok(match kind {
            0 if payload <= 1 => SgbinValueRef::Bool(payload == 1),
            1 => SgbinValueRef::I64(payload as i64),
            2 if payload >> 32 == 0 => SgbinValueRef::F32(f32::from_bits(low)),
            3 if payload >> 32 == 0 => SgbinValueRef::String(self.string_at(low)?),
            4 if payload >> 32 == 0 => SgbinValueRef::NodeRef(low),
            5 if payload == 0 => SgbinValueRef::Null,
            6 if payload >> 32 == 0 => {
                let rgba = low.to_le_bytes();
                SgbinValueRef::ColorRGBA8([rgba[0], rgba[1], rgba[2], rgba[3]])
            },
            7 if payload >> 32 == 0 => SgbinValueRef::LengthU(f32::from_bits(low)),
            8 if payload >> 32 == 0 => SgbinValueRef::PercentF32(f32::from_bits(low)),
            9 if payload >> 32 == 0 => SgbinValueRef::DurationMs(low),
            10 if payload >> 32 == 0 => SgbinValueRef::AngleRadF32(f32::from_bits(low)),
            11 if payload >> 32 == 0 => SgbinValueRef::GridTrackFrF32(f32::from_bits(low)),
            12 if payload >> 32 == 0 => SgbinValueRef::SignalRef(low),
            _ => {
                return Err(SgbinError::InvalidPropertyValue {
                    node: u32::MAX,
                    property: index as u32,
                });
            },
        })
    }

    fn validate_signals(&self) -> Result<(), SgbinError> {
        for index in 0..self.signal_count {
            let offset = self.signal_offset + index * SIGNAL_RECORD_BYTES;
            let kind = get_u16(self.bytes(), offset)?;
            let ease = get_u16(self.bytes(), offset + 2)?;
            let source = get_u32(self.bytes(), offset + 4)?;
            let a = get_f32(self.bytes(), offset + 8)?;
            let b = get_f32(self.bytes(), offset + 12)?;
            let c = get_f32(self.bytes(), offset + 16)?;
            let current = get_f32(self.bytes(), offset + 20)?;
            if self.bytes()[offset + 24..offset + 32].iter().any(|byte| *byte != 0)
                || kind > 1 || ease > 5 || !a.is_finite() || !b.is_finite()
                || !c.is_finite() || !current.is_finite()
            {
                return Err(SgbinError::InvalidSignal(index as u32));
            }
            if kind == 0
                && (a != 0.0 || b != 0.0 || c != 0.0 || source != NO_INDEX || ease != 0)
            {
                return Err(SgbinError::InvalidSignal(index as u32));
            }
            if kind == 1
                && (c <= 0.0 || (source != NO_INDEX && source as usize >= self.signal_count))
            {
                return Err(SgbinError::InvalidSignal(index as u32));
            }
        }

        // Signal edges form a functional graph (at most one source per signal).
        // Floyd's cycle detector keeps validation allocation-free. The trade-off
        // is quadratic worst-case time for a long acyclic dependency chain.
        let next_signal = |index: usize| -> Result<Option<usize>, SgbinError> {
            let offset = self.signal_offset + index * SIGNAL_RECORD_BYTES;
            if get_u16(self.bytes(), offset)? == 0 {
                return Ok(None);
            }
            let source = get_u32(self.bytes(), offset + 4)?;
            Ok((source != NO_INDEX).then_some(source as usize))
        };
        for start in 0..self.signal_count {
            let mut slow = Some(start);
            let mut fast = Some(start);
            loop {
                slow = match slow { Some(index) => next_signal(index)?, None => None };
                fast = match fast {
                    Some(index) => match next_signal(index)? {
                        Some(next) => next_signal(next)?,
                        None => None,
                    },
                    None => None,
                };
                match (slow, fast) {
                    (Some(left), Some(right)) if left == right => return Err(SgbinError::SignalCycle),
                    (Some(_), Some(_)) => {},
                    _ => break,
                }
            }
        }
        Ok(())
    }

    fn validate_properties(&self) -> Result<(), SgbinError> {
        // The writer stores property ranges consecutively in preorder. Requiring
        // that exact partition proves coverage and disjointness without a bitmap.
        let mut expected_start = 0usize;
        for node_index in 0..self.node_count {
            let node = self.node(node_index)?;
            let start = node.prop_start as usize;
            let end = start.checked_add(node.prop_count as usize).ok_or(SgbinError::Overflow)?;
            if start != expected_start || end > self.prop_count {
                return Err(SgbinError::InvalidPropertyRange);
            }
            for property_index in start..end {
                let offset = self.prop_offset
                    .checked_add(property_index.checked_mul(PROP_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
                    .ok_or(SgbinError::Overflow)?;
                let key_offset = get_u32(self.bytes(), offset)?;
                let key = self.string_at(key_offset)?;
                if key.is_empty() {
                    return Err(SgbinError::InvalidPropertyKey {
                        node: node.stable_node_id,
                        key: String::new(),
                    });
                }
                for previous in start..property_index {
                    let previous_offset = self.prop_offset
                        .checked_add(previous.checked_mul(PROP_RECORD_BYTES).ok_or(SgbinError::Overflow)?)
                        .ok_or(SgbinError::Overflow)?;
                    let previous_key = self.string_at(get_u32(self.bytes(), previous_offset)?)?;
                    if previous_key == key {
                        return Err(SgbinError::InvalidPropertyKey {
                            node: node.stable_node_id,
                            key: key.to_owned(),
                        });
                    }
                }
                if get_u16(self.bytes(), offset + 6)? != 0 {
                    return Err(SgbinError::NonZeroReserved("PropTable flags"));
                }
                match self.decode_property(property_index)? {
                    SgbinValueRef::F32(value)
                    | SgbinValueRef::LengthU(value)
                    | SgbinValueRef::PercentF32(value)
                    | SgbinValueRef::AngleRadF32(value) if !value.is_finite() => {
                        return Err(SgbinError::InvalidPropertyValue {
                            node: node_index as u32,
                            property: property_index as u32,
                        });
                    },
                    SgbinValueRef::GridTrackFrF32(value) if !value.is_finite() || value < 0.0 => {
                        return Err(SgbinError::InvalidPropertyValue {
                            node: node_index as u32,
                            property: property_index as u32,
                        });
                    },
                    SgbinValueRef::NodeRef(target) if target as usize >= self.node_count => {
                        return Err(SgbinError::InvalidPropertyReference);
                    },
                    SgbinValueRef::SignalRef(target) if target as usize >= self.signal_count => {
                        return Err(SgbinError::InvalidPropertyReference);
                    },
                    _ => {},
                }
            }
            expected_start = end;
        }
        if expected_start != self.prop_count {
            return Err(SgbinError::InvalidPropertyRange);
        }
        Ok(())
    }

    fn validate_nodes(&self) -> Result<(), SgbinError> {
        for index in 0..self.node_count {
            let offset = self.node_offset + index * NODE_RECORD_BYTES;
            NodeKind::try_from(get_u16(self.bytes(), offset)?)?;
            if get_u16(self.bytes(), offset + 2)? != 0 {
                return Err(SgbinError::NonZeroReserved("NodeArena flags"));
            }
            let stable_id = get_u32(self.bytes(), offset + 4)?;
            if stable_id == 0 {
                return Err(SgbinError::InvalidStableNodeId(stable_id));
            }
            for previous in 0..index {
                if get_u32(self.bytes(), self.node_offset + previous * NODE_RECORD_BYTES + 4)? == stable_id {
                    return Err(SgbinError::InvalidStableNodeId(stable_id));
                }
            }
            if self.bytes()[offset + 26..offset + 32].iter().any(|byte| *byte != 0) {
                return Err(SgbinError::NonZeroReserved("NodeArena record"));
            }
        }

        // Preorder subtree sizes form a complete partition of NodeArena. Walking
        // child/sibling links with scalar cursors detects cycles, reused children,
        // and gaps without allocating traversal stacks or parent bitmaps.
        for index in 0..self.node_count {
            let record = self.node(index)?;
            let mut child = record.first_child_index;
            let mut expected_child = index.checked_add(1).ok_or(SgbinError::Overflow)?;
            let mut subtree_nodes = 1usize;
            while let Some(child_index) = child {
                let child_index = child_index as usize;
                if child_index != expected_child || child_index >= self.node_count {
                    return Err(SgbinError::InvalidNodeTopology);
                }
                let child_record = self.node(child_index)?;
                let child_bytes = child_record.subtree_bytes as usize;
                if child_bytes < NODE_RECORD_BYTES || child_bytes % NODE_RECORD_BYTES != 0 {
                    return Err(SgbinError::InvalidSubtreeSize);
                }
                let child_nodes = child_bytes / NODE_RECORD_BYTES;
                subtree_nodes = subtree_nodes.checked_add(child_nodes).ok_or(SgbinError::Overflow)?;
                expected_child = child_index.checked_add(child_nodes).ok_or(SgbinError::Overflow)?;
                if expected_child > self.node_count {
                    return Err(SgbinError::InvalidSubtreeSize);
                }
                child = child_record.next_sibling_index;
            }
            let expected_bytes = subtree_nodes.checked_mul(NODE_RECORD_BYTES).ok_or(SgbinError::Overflow)?;
            if record.subtree_bytes as usize != expected_bytes || expected_bytes > self.node_count * NODE_RECORD_BYTES {
                return Err(SgbinError::InvalidSubtreeSize);
            }
        }

        if self.node(0)?.kind != NodeKind::Root
            || self.node(0)?.next_sibling_index.is_some()
            || self.node(0)?.subtree_bytes as usize != self.node_count * NODE_RECORD_BYTES
        {
            return Err(SgbinError::InvalidNodeTopology);
        }
        Ok(())
    }
}


fn property_value(value: SgbinValueRef<'_>) -> PropertyValue {
    match value {
        SgbinValueRef::Bool(value) => PropertyValue::Bool(value),
        SgbinValueRef::I64(value) => PropertyValue::I64(value),
        SgbinValueRef::F32(value) => PropertyValue::F32(value),
        SgbinValueRef::String(value) => PropertyValue::String(value.to_owned()),
        SgbinValueRef::NodeRef(value) => PropertyValue::NodeRef(value),
        SgbinValueRef::Null => PropertyValue::Null,
        SgbinValueRef::ColorRGBA8(value) => PropertyValue::ColorRGBA8(value),
        SgbinValueRef::LengthU(value) => PropertyValue::LengthU(value),
        SgbinValueRef::PercentF32(value) => PropertyValue::PercentF32(value),
        SgbinValueRef::DurationMs(value) => PropertyValue::DurationMs(value),
        SgbinValueRef::AngleRadF32(value) => PropertyValue::AngleRadF32(value),
        SgbinValueRef::GridTrackFrF32(value) => PropertyValue::GridTrackFrF32(value),
        SgbinValueRef::SignalRef(value) => PropertyValue::SignalRef(value),
    }
}

fn parse_string_table(
    bytes: &[u8],
    offset: usize,
    length: usize,
) -> Result<(), SgbinError> {
    let end = checked_add(offset, length)?;
    let mut cursor = offset;
    while cursor < end {
        if end - cursor < 4 {
            return Err(SgbinError::InvalidStringTable);
        }
        let byte_length = get_u32(bytes, cursor)? as usize;
        let data_start = checked_add(cursor, 4)?;
        let data_end = checked_add(data_start, byte_length)?;
        if data_end > end {
            return Err(SgbinError::InvalidStringTable);
        }
        std::str::from_utf8(
            bytes.get(data_start..data_end).ok_or(SgbinError::InvalidStringTable)?,
        ).map_err(|_| SgbinError::InvalidUtf8)?;
        let next = align_up(data_end, 4)?;
        if next > end || bytes[data_end..next].iter().any(|byte| *byte != 0) {
            return Err(SgbinError::InvalidStringTable);
        }
        cursor = next;
    }
    if cursor != end {
        return Err(SgbinError::InvalidStringTable);
    }
    Ok(())
}

fn decode_optional_index(value: u32) -> Option<u32> {
    if value == NO_INDEX { None } else { Some(value) }
}

fn checked_region<'a>(
    bytes: &'a [u8],
    offset: usize,
    length: usize,
    name: &'static str,
) -> Result<&'a [u8], SgbinError> {
    let end = checked_add(offset, length)?;
    bytes.get(offset..end).ok_or(SgbinError::OutOfBounds(name))
}

fn verify_zero_padding(bytes: &[u8], start: usize, end: usize) -> Result<(), SgbinError> {
    if start > end
        || bytes
            .get(start..end)
            .ok_or(SgbinError::OutOfBounds("padding"))?
            .iter()
            .any(|byte| *byte != 0)
    {
        return Err(SgbinError::NonZeroReserved("section padding"));
    }
    Ok(())
}

fn checked_add(left: usize, right: usize) -> Result<usize, SgbinError> {
    left.checked_add(right).ok_or(SgbinError::Overflow)
}

fn checked_mul(left: usize, right: usize) -> Result<usize, SgbinError> {
    left.checked_mul(right).ok_or(SgbinError::Overflow)
}

fn align_up(value: usize, alignment: usize) -> Result<usize, SgbinError> {
    let mask = alignment - 1;
    checked_add(value, mask).map(|value| value & !mask)
}

fn u32_from(value: usize) -> Result<u32, SgbinError> {
    u32::try_from(value).map_err(|_| SgbinError::Overflow)
}

fn get_u16(bytes: &[u8], offset: usize) -> Result<u16, SgbinError> {
    let raw = bytes
        .get(offset..offset + 2)
        .ok_or(SgbinError::OutOfBounds("u16"))?;
    Ok(u16::from_le_bytes([raw[0], raw[1]]))
}

fn get_u32(bytes: &[u8], offset: usize) -> Result<u32, SgbinError> {
    let raw = bytes
        .get(offset..offset + 4)
        .ok_or(SgbinError::OutOfBounds("u32"))?;
    Ok(u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]))
}

fn get_u64(bytes: &[u8], offset: usize) -> Result<u64, SgbinError> {
    let raw = bytes
        .get(offset..offset + 8)
        .ok_or(SgbinError::OutOfBounds("u64"))?;
    Ok(u64::from_le_bytes([
        raw[0], raw[1], raw[2], raw[3], raw[4], raw[5], raw[6], raw[7],
    ]))
}

fn get_f32(bytes: &[u8], offset: usize) -> Result<f32, SgbinError> {
    Ok(f32::from_bits(get_u32(bytes, offset)?))
}

fn put_u16(bytes: &mut [u8], offset: usize, value: u16) -> Result<(), SgbinError> {
    bytes
        .get_mut(offset..offset + 2)
        .ok_or(SgbinError::OutOfBounds("write u16"))?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_u32(bytes: &mut [u8], offset: usize, value: u32) -> Result<(), SgbinError> {
    bytes
        .get_mut(offset..offset + 4)
        .ok_or(SgbinError::OutOfBounds("write u32"))?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_u64(bytes: &mut [u8], offset: usize, value: u64) -> Result<(), SgbinError> {
    bytes
        .get_mut(offset..offset + 8)
        .ok_or(SgbinError::OutOfBounds("write u64"))?
        .copy_from_slice(&value.to_le_bytes());
    Ok(())
}

fn put_f32(bytes: &mut [u8], offset: usize, value: f32) -> Result<(), SgbinError> {
    put_u32(bytes, offset, value.to_bits())
}

#[cfg(test)]
mod tests {
    use crate::{NodeKind, Property, PropertyValue, ResolvedDocument, SceneNode};

    use super::{SceneGraphView, SgbinError};

    fn document() -> ResolvedDocument {
        let mut doc = ResolvedDocument::new();
        doc.nodes[0].set_property(Property::new(
            "theme",
            PropertyValue::String("dark".to_owned()),
        ));
        let mut text = SceneNode::new(2, NodeKind::Run);
        text.set_property(Property::new(
            "text",
            PropertyValue::String("SGBIN ✓".to_owned()),
        ));
        doc.nodes[0].children.push(1);
        doc.nodes.push(text);
        doc
    }

    #[test]
    fn canonical_writer_round_trips_zero_copy() {
        let doc = document();
        let first = doc.write_sgbin().expect("writer must succeed");
        let second = doc.write_sgbin().expect("writer must be deterministic");
        assert_eq!(first, second);
        assert_eq!(&first[0..4], b"SGBN");
        let view = SceneGraphView::parse_zero_copy(&first).expect("reader must validate");
        assert_eq!(view.node_count(), 2);
        assert_eq!(view.children(0).expect("children"), vec![1]);
        assert_eq!(view.property_str(1, "text").expect("property"), Some("SGBIN ✓"));
    }

    #[test]
    fn owned_view_keeps_an_independent_immutable_backing_store() {
        let bytes = document().write_sgbin().expect("write");
        let view = SceneGraphView::parse_owned(bytes.clone()).expect("owned parse");
        assert_eq!(view.node_count(), 2);
        assert_eq!(view.property_str(1, "text").expect("property"), Some("SGBIN ✓"));
        let scene = crate::HybridScene::new(view);
        assert_eq!(scene.base().node_count(), 2);
    }

    #[test]
    fn rejects_bad_magic_and_trailing_data() {
        let bytes = document().write_sgbin().expect("write");
        let mut bad_magic = bytes.clone();
        bad_magic[0] = b'X';
        assert_eq!(
            SceneGraphView::parse_zero_copy(&bad_magic).unwrap_err(),
            SgbinError::InvalidMagic
        );

        let mut trailing = bytes;
        trailing.push(0);
        assert_eq!(
            SceneGraphView::parse_zero_copy(&trailing).unwrap_err(),
            SgbinError::TrailingBytes
        );
    }

    #[test]
    fn rejects_nonzero_reserved_fields() {
        let mut bytes = document().write_sgbin().expect("write");
        bytes[0x3F] = 1;
        assert!(matches!(
            SceneGraphView::parse_zero_copy(&bytes),
            Err(SgbinError::NonZeroReserved(_))
        ));
    }
}
