//! Fixed-width paint opcode emission from a validated UIAI layout.
//!
//! The opcode itself is exactly 64 bytes. Variable-sized text, gradient, path
//! and image data live in parallel resource tables and are addressed by u32
//! indices. All geometry is in logical page pixels.

use serde::{Deserialize, Serialize};

use crate::{
    absolute_layout_boxes, HybridLayoutResult, NodeKind, PropertyValue, ResolvedDocument,
};

/// A layer whose transform/opacity can change without rebuilding its display list.
pub const ANIMATED_LAYER: u32 = 1 << 0;

/// One operation in the flat paint stream.
#[repr(u32)]
#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub enum PaintOpcode {
    /// Filled axis-aligned rectangle.
    DrawRect = 1,
    /// Filled rounded rectangle.
    DrawRoundedRect = 2,
    /// Linear gradient using a resource-table entry.
    DrawLinearGradient = 3,
    /// Drop shadow.
    DrawDropShadow = 4,
    /// Shaped text resource.
    DrawTextRun = 5,
    /// Vector path resource.
    DrawPath = 6,
    /// Image resource.
    DrawImage = 7,
    /// Begin a stacking/layer context.
    PushLayer = 8,
    /// End the most recently pushed layer.
    PopLayer = 9,
    /// Begin a transform/reference frame.
    PushTransform = 10,
    /// End the most recently pushed transform.
    PopTransform = 11,
    /// Begin a clip.
    PushClip = 12,
    /// End the most recently pushed clip.
    PopClip = 13,
    /// Backdrop blur filter.
    BackdropBlur = 14,
}

impl TryFrom<u32> for PaintOpcode {
    type Error = PaintStreamError;

    fn try_from(value: u32) -> Result<Self, Self::Error> {
        Ok(match value {
            1 => Self::DrawRect,
            2 => Self::DrawRoundedRect,
            3 => Self::DrawLinearGradient,
            4 => Self::DrawDropShadow,
            5 => Self::DrawTextRun,
            6 => Self::DrawPath,
            7 => Self::DrawImage,
            8 => Self::PushLayer,
            9 => Self::PopLayer,
            10 => Self::PushTransform,
            11 => Self::PopTransform,
            12 => Self::PushClip,
            13 => Self::PopClip,
            14 => Self::BackdropBlur,
            other => return Err(PaintStreamError::UnknownOpcode(other)),
        })
    }
}

/// 64-byte, repr(C) paint operation shared with native render adapters.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PaintOp {
    /// PaintOpcode discriminant.
    pub opcode: u32,
    /// Operation flags, including ANIMATED_LAYER.
    pub flags: u32,
    /// Dense UIAI node index.
    pub node_idx: u32,
    /// Resource-table index for text, gradient, path or image operations.
    pub resource_idx: u32,
    /// X, Y, width and height in logical page pixels.
    pub bounds: [f32; 4],
    /// Opcode-specific packed scalar data.
    pub data: [u32; 8],
}

impl PaintOp {
    /// Create an operation with zeroed opcode payload.
    pub fn new(
        opcode: PaintOpcode,
        flags: u32,
        node_idx: u32,
        resource_idx: u32,
        bounds: [f32; 4],
    ) -> Self {
        Self {
            opcode: opcode as u32,
            flags,
            node_idx,
            resource_idx,
            bounds,
            data: [0; 8],
        }
    }

    /// Decode the operation kind.
    pub fn kind(&self) -> Result<PaintOpcode, PaintStreamError> {
        PaintOpcode::try_from(self.opcode)
    }

    /// Interpret the first payload word as an RGBA8 colour.
    pub fn color_rgba8(&self) -> [u8; 4] {
        self.data[0].to_le_bytes()
    }

    /// Set the first payload word to an RGBA8 colour.
    pub fn set_color_rgba8(&mut self, color: [u8; 4]) {
        self.data[0] = u32::from_le_bytes(color);
    }

    /// Return the rectangle bounds.
    pub fn rect_bounds(&self) -> (f32, f32, f32, f32) {
        (self.bounds[0], self.bounds[1], self.bounds[2], self.bounds[3])
    }
}

/// One colour stop in a linear gradient.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub struct PaintGradientStop {
    /// Normalized position.
    pub offset: f32,
    /// RGBA colour.
    pub color: [u8; 4],
}

/// Linear gradient resource.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct LinearGradientResource {
    /// Start point relative to the operation bounds.
    pub start: [f32; 2],
    /// End point relative to the operation bounds.
    pub end: [f32; 2],
    /// Ordered stops.
    pub stops: Vec<PaintGradientStop>,
}

/// One vector path command.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq, Serialize)]
pub enum PathCommand {
    /// Move to an absolute point relative to the path bounds.
    MoveTo(f32, f32),
    /// Draw a line to an absolute point.
    LineTo(f32, f32),
    /// Cubic Bezier curve.
    CurveTo(f32, f32, f32, f32, f32, f32),
    /// Close the current subpath.
    Close,
}

/// Vector path resource. The path is filled with a solid RGBA8 colour.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct PathResource {
    /// Path commands.
    pub commands: Vec<PathCommand>,
    /// Fill colour.
    pub color: [u8; 4],
}

/// Text run data prepared by the UIAI text/layout stage. Font shaping is
/// performed by servo-fonts in the Paint adapter before the glyphs reach WR.
#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
pub struct TextRunResource {
    /// UTF-8 source string.
    pub text: String,
    /// CSS pixel font size.
    pub font_size: f32,
    /// Font family name or generic family.
    pub font_family: String,
    /// Font weight (100..900).
    pub font_weight: u16,
    /// Text colour.
    pub color: [u8; 4],
}

/// Decoded image reference. Actual ImageKey resolution belongs to Paint's
/// per-Painter resource cache, never to the safe UIAI core.
#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
pub struct ImageResource {
    /// Stable source/resource identity.
    pub resource_id: String,
}

/// Variable-length resource tables associated with a flat PaintOp stream.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PaintResources {
    /// Linear gradient resources.
    pub gradients: Vec<LinearGradientResource>,
    /// Text runs.
    pub text_runs: Vec<TextRunResource>,
    /// Vector path resources.
    pub paths: Vec<PathResource>,
    /// Image references.
    pub images: Vec<ImageResource>,
}

/// A validated paint stream and its auxiliary resources.
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
pub struct PaintStream {
    /// Flat fixed-width operations.
    pub ops: Vec<PaintOp>,
    /// Variable-sized referenced data.
    pub resources: PaintResources,
}

impl PaintStream {
    /// Validate stack balance and all operation resource indices.
    pub fn validate(&self) -> Result<(), PaintStreamError> {
        verify_paint_stream_balance(&self.ops)?;
        for operation in &self.ops {
            let kind = operation.kind()?;
            let in_range = match kind {
                PaintOpcode::DrawLinearGradient => operation.resource_idx as usize < self.resources.gradients.len(),
                PaintOpcode::DrawTextRun => operation.resource_idx as usize < self.resources.text_runs.len(),
                PaintOpcode::DrawPath => operation.resource_idx as usize < self.resources.paths.len(),
                PaintOpcode::DrawImage => operation.resource_idx as usize < self.resources.images.len(),
                _ => true,
            };
            if !in_range {
                return Err(PaintStreamError::ResourceOutOfBounds {
                    opcode: kind,
                    index: operation.resource_idx,
                });
            }
            if operation.bounds.iter().any(|value| !value.is_finite()) {
                return Err(PaintStreamError::NonFiniteBounds);
            }
        }
        Ok(())
    }
}

/// Builder that guarantees every push has a matching pop before finish.
#[derive(Default)]
pub struct PaintStreamBuilder {
    stream: PaintStream,
}

impl PaintStreamBuilder {
    /// Append one fixed-width operation.
    pub fn push(&mut self, operation: PaintOp) {
        self.stream.ops.push(operation);
    }

    /// Mutable resource tables used while emitting.
    pub fn resources_mut(&mut self) -> &mut PaintResources {
        &mut self.stream.resources
    }

    /// Finalize after verifying LIFO stack discipline and resource indices.
    pub fn finish(self) -> Result<PaintStream, PaintStreamError> {
        self.stream.validate()?;
        Ok(self.stream)
    }
}

/// Paint stream structural or resource validation error.
#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PaintStreamError {
    /// Unknown fixed-width operation code.
    UnknownOpcode(u32),
    /// A pop operation does not match the top of the corresponding stack.
    StackMismatch { expected: PaintOpcode, found: PaintOpcode },
    /// A pushed context has no matching pop.
    UnclosedStack(PaintOpcode),
    /// A referenced variable-sized resource does not exist.
    ResourceOutOfBounds { opcode: PaintOpcode, index: u32 },
    /// Geometry contains NaN or infinity.
    NonFiniteBounds,
    /// Resource payload is invalid.
    InvalidResource(&'static str),
}

impl std::fmt::Display for PaintStreamError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for PaintStreamError {}

/// Verify that the layer, transform and clip stacks are balanced and LIFO.
///
/// Distinct context types cannot be closed by a different pop operation.
pub fn verify_paint_stream_balance(ops: &[PaintOp]) -> Result<(), PaintStreamError> {
    let mut stack = Vec::new();
    for operation in ops {
        let kind = operation.kind()?;
        match kind {
            PaintOpcode::PushLayer
            | PaintOpcode::PushTransform
            | PaintOpcode::PushClip => stack.push(kind),
            PaintOpcode::PopLayer => pop_expected(&mut stack, PaintOpcode::PushLayer, kind)?,
            PaintOpcode::PopTransform => pop_expected(&mut stack, PaintOpcode::PushTransform, kind)?,
            PaintOpcode::PopClip => pop_expected(&mut stack, PaintOpcode::PushClip, kind)?,
            _ => {},
        }
    }
    if let Some(unclosed) = stack.pop() {
        return Err(PaintStreamError::UnclosedStack(unclosed));
    }
    Ok(())
}

fn pop_expected(
    stack: &mut Vec<PaintOpcode>,
    expected: PaintOpcode,
    found: PaintOpcode,
) -> Result<(), PaintStreamError> {
    match stack.pop() {
        Some(actual) if actual == expected => Ok(()),
        _ => Err(PaintStreamError::StackMismatch { expected, found }),
    }
}

/// Emit a basic native paint stream from the already-resolved UIAI document and
/// its layout snapshot. Complex resources are emitted when their canonical
/// properties are present; unsupported nodes are not assigned invented styles.
pub fn emit_paint_stream(
    document: &ResolvedDocument,
    layout: &HybridLayoutResult,
) -> Result<PaintStream, PaintStreamError> {
    if layout.error.is_some() || layout.boxes.len() != document.nodes.len() {
        return Err(PaintStreamError::InvalidResource("layout/document mismatch"));
    }

    let absolute = absolute_layout_boxes(layout);
    let mut builder = PaintStreamBuilder::default();

    for (node_index, node) in document.nodes.iter().enumerate() {
        let Some(bounds) = absolute.get(node_index) else {
            return Err(PaintStreamError::InvalidResource("missing node geometry"));
        };
        if !layout.visible.get(node_index).copied().unwrap_or(false)
            || bounds.w <= 0.0
            || bounds.h <= 0.0
        {
            continue;
        }
        let rect = [bounds.x, bounds.y, bounds.w, bounds.h];

        if let Some(PropertyValue::ColorRGBA8(color)) =
            node.property("background-color").or_else(|| node.property("background"))
        {
            let mut op = PaintOp::new(PaintOpcode::DrawRect, 0, node_index as u32, 0, rect);
            op.set_color_rgba8(*color);
            builder.push(op);
        }

        if let Some(PropertyValue::String(text)) = node.property("text")
            && !text.is_empty()
        {
            let font_size = match node.property("font-size") {
                Some(PropertyValue::F32(value) | PropertyValue::LengthU(value)) => *value,
                _ => 16.0,
            };
            let font_family = match node.property("font-family") {
                Some(PropertyValue::String(value)) => value.clone(),
                _ => "sans-serif".to_owned(),
            };
            let color = match node.property("color") {
                Some(PropertyValue::ColorRGBA8(value)) => *value,
                _ => [0, 0, 0, 255],
            };
            let resource_idx = builder.resources_mut().text_runs.len() as u32;
            builder.resources_mut().text_runs.push(TextRunResource {
                text: text.clone(),
                font_size,
                font_family,
                font_weight: 400,
                color,
            });
            builder.push(PaintOp::new(
                PaintOpcode::DrawTextRun,
                0,
                node_index as u32,
                resource_idx,
                rect,
            ));
        }

        if node.kind == NodeKind::Image {
            if let Some(PropertyValue::String(source)) =
                node.property("src").or_else(|| node.property("attr.src"))
            {
                let resource_idx = builder.resources_mut().images.len() as u32;
                builder.resources_mut().images.push(ImageResource {
                    resource_id: source.clone(),
                });
                builder.push(PaintOp::new(
                    PaintOpcode::DrawImage,
                    0,
                    node_index as u32,
                    resource_idx,
                    rect,
                ));
            }
        }
    }

    builder.finish()
}

#[cfg(test)]
mod tests {
    use std::mem::size_of;

    use super::{
        PaintOp, PaintOpcode, PaintStreamBuilder, PaintStreamError,
        verify_paint_stream_balance,
    };

    #[test]
    fn paint_op_abi_is_exactly_sixty_four_bytes() {
        assert_eq!(size_of::<PaintOp>(), 64);
    }

    #[test]
    fn paint_stream_balance_requires_lifo_and_type_matching() {
        let op = |kind| PaintOp::new(kind, 0, 1, 0, [0.0, 0.0, 10.0, 10.0]);
        assert!(verify_paint_stream_balance(&[
            op(PaintOpcode::PushLayer),
            op(PaintOpcode::PushClip),
            op(PaintOpcode::PopClip),
            op(PaintOpcode::PopLayer),
        ]).is_ok());
        assert_eq!(
            verify_paint_stream_balance(&[
                op(PaintOpcode::PushLayer),
                op(PaintOpcode::PopClip),
            ]),
            Err(PaintStreamError::StackMismatch {
                expected: PaintOpcode::PushLayer,
                found: PaintOpcode::PopClip,
            })
        );
    }

    #[test]
    fn builder_rejects_an_unclosed_context() {
        let mut builder = PaintStreamBuilder::default();
        builder.push(PaintOp::new(
            PaintOpcode::PushTransform,
            0,
            1,
            0,
            [0.0, 0.0, 1.0, 1.0],
        ));
        assert_eq!(
            builder.finish().unwrap_err(),
            PaintStreamError::UnclosedStack(PaintOpcode::PushTransform)
        );
    }
}
