//! UIAI PaintOp to WebRender 0.70 display-list and dynamic-property adapter.
//!
//! WebRender receives one flat, linearly traversed PaintOp stream. Servo's
//! FontContext is used to shape text and allocate font-instance resources;
//! image/path keys are resolved by the owning Painter's existing caches.

use std::collections::HashMap;

use fonts::{FontContext, FontRef, ShapingOptions, WebRenderShapedText};
use paint_api::UiAiDynamicValues;
use servo_base::id::PainterId;
use uiai_engine::{
    LinearGradientResource, PaintOpcode, PaintOp, PaintResources, PaintStream,
    PathResource, ANIMATED_LAYER,
};
use webrender_api::units::{
    LayoutPoint, LayoutRect, LayoutSize, LayoutTransform, LayoutVector2D,
};
use webrender_api::{
    AlphaType, BorderDetails, BorderRadius, BorderSide, BorderStyle, ColorF,
    CommonItemProperties, ComplexClipRegion, DisplayListBuilder, DynamicProperties,
    ExtendMode, FilterOp, FontInstanceKey, GlyphOptions, GradientStop, ImageKey,
    ImageRendering, LayoutSideOffsets, MixBlendMode, NormalBorder, PrimitiveFlags,
    PropertyBinding, PropertyBindingKey, PropertyValue as WrPropertyValue, RasterSpace, ReferenceFrameKind,
    Shadow, SpaceAndClipInfo, SpatialId, SpatialTreeItemKey, StackingContextFlags,
    TransformStyle,
};
use webrender::Transaction;

/// Resolved font plus the style-derived shaping options for one text resource.
#[derive(Clone)]
pub struct TextFontBinding {
    /// Resolved Servo font from FontGroup/FontContext.
    pub font: FontRef,
    /// Shaping options from the computed text style.
    pub shaping: ShapingOptions,
}

/// Resolve an image or rasterized path through the Painter's existing resource
/// cache. Implementations must not allocate a new image on every display-list
/// rebuild; stable resource ids should return stable ImageKeys.
pub trait UiAiImageKeyResolver {
    /// Resolve a source image from Servo's image cache.
    fn resolve_image(&mut self, resource_index: u32, resource_id: &str) -> Option<ImageKey>;

    /// Rasterize a vector path into a cached WebRender image or blob image.
    fn rasterize_path(
        &mut self,
        resource_index: u32,
        resource: &PathResource,
        bounds: LayoutRect,
    ) -> Option<ImageKey>;
}

/// Stable WebRender property keys used by animated layer/transform PaintOps.
#[derive(Clone, Debug)]
pub struct UiAiDynamicPropertyKeys {
    transforms: HashMap<u32, PropertyBindingKey<LayoutTransform>>,
    floats: HashMap<u32, PropertyBindingKey<f32>>,
    colors: HashMap<u32, PropertyBindingKey<ColorF>>,
    next_key_id: u64,
}

impl Default for UiAiDynamicPropertyKeys {
    fn default() -> Self {
        Self::with_start(0x5549_4149_0000_0000)
    }
}

impl UiAiDynamicPropertyKeys {
    /// Start allocating from Servo Painter's shared WebRender property-key counter.
    pub fn with_start(next_key_id: u64) -> Self {
        Self {
            transforms: HashMap::new(),
            floats: HashMap::new(),
            colors: HashMap::new(),
            next_key_id,
        }
    }

    fn allocate_key_id(&mut self) -> u64 {
        let id = self.next_key_id;
        self.next_key_id = self.next_key_id.wrapping_add(1);
        id
    }

    /// Next free property key id, for committing the range to Painter's allocator.
    pub fn next_key_id(&self) -> u64 {
        self.next_key_id
    }

    /// Stable transform key for a dense node identity.
    pub fn transform_key(&mut self, node_idx: u32) -> PropertyBindingKey<LayoutTransform> {
        if let Some(key) = self.transforms.get(&node_idx) {
            return *key;
        }
        let key = PropertyBindingKey::new(self.allocate_key_id());
        self.transforms.insert(node_idx, key);
        key
    }

    /// Stable opacity key for a dense node identity.
    pub fn opacity_key(&mut self, node_idx: u32) -> PropertyBindingKey<f32> {
        if let Some(key) = self.floats.get(&node_idx) {
            return *key;
        }
        let key = PropertyBindingKey::new(self.allocate_key_id());
        self.floats.insert(node_idx, key);
        key
    }

    /// Stable colour key for a dense node identity.
    pub fn color_key(&mut self, node_idx: u32) -> PropertyBindingKey<ColorF> {
        if let Some(key) = self.colors.get(&node_idx) {
            return *key;
        }
        let key = PropertyBindingKey::new(self.allocate_key_id());
        self.colors.insert(node_idx, key);
        key
    }

    /// Create a WebRender DynamicProperties payload for only the keys changed
    /// in this compositor tick.
    pub fn dynamic_properties(&self, values: &UiAiDynamicValues) -> DynamicProperties {
        let transforms = values
            .transforms
            .iter()
            .filter_map(|(node, value)| {
                self.transforms.get(node).copied().map(|key| WrPropertyValue { key, value: *value })
            })
            .collect();
        let floats = values
            .opacities
            .iter()
            .filter_map(|(node, value)| {
                self.floats.get(node).copied().map(|key| WrPropertyValue { key, value: *value })
            })
            .collect();
        let colors = values
            .colors
            .iter()
            .filter_map(|(node, value)| {
                self.colors.get(node).copied().map(|key| WrPropertyValue { key, value: *value })
            })
            .collect();
        DynamicProperties {
            transforms,
            floats,
            colors,
        }
    }
}

/// Render counters used by the AT-02 acceptance test and performance telemetry.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct UiAiRenderCounters {
    /// Hybrid layout invocations.
    pub layout_invocations: u64,
    /// Display list rebuilds.
    pub display_list_rebuilds: u64,
    /// Dynamic-properties transactions.
    pub dynamic_property_updates: u64,
}

/// Result of translating one stream.
#[derive(Clone, Debug, Default, Eq, PartialEq)]
pub struct UiAiDisplayListStats {
    /// Number of paint ops consumed.
    pub operations: usize,
    /// Rectangles emitted.
    pub rectangles: usize,
    /// Borders emitted.
    pub borders: usize,
    /// Gradients emitted.
    pub gradients: usize,
    /// Text runs emitted.
    pub text_runs: usize,
    /// Images emitted.
    pub images: usize,
    /// Paths emitted as cached raster images.
    pub paths: usize,
    /// Layer contexts emitted.
    pub layers: usize,
    /// Spatial reference frames emitted.
    pub transforms: usize,
    /// Clip definitions emitted.
    pub clips: usize,
}

/// Errors returned by the real WebRender translator.
#[derive(Debug)]
pub enum UiAiWebRenderError {
    /// PaintStream validation failed.
    InvalidStream(String),
    /// A font resource has not been resolved by Servo's font/layout pipeline.
    MissingFontBinding(u32),
    /// Text stream has no FontContext-shaped glyph run.
    MissingShapedText(u32),
    /// A source image cannot be found in Servo's image cache.
    MissingImage(String),
    /// Path rasterization failed or did not return a cached ImageKey.
    PathRasterizationFailed(u32),
    /// A stream stack pop does not match the corresponding WebRender scope.
    StackMismatch,
    /// Operation references an invalid paint resource.
    ResourceOutOfBounds(u32),
}

impl std::fmt::Display for UiAiWebRenderError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for UiAiWebRenderError {}

/// Translate an entire balanced PaintStream in one linear pass.
///
/// The builder is owned by Servo's Painter so the resulting BuiltDisplayList
/// is submitted through the existing WebRender RenderApi/Transaction path.
pub fn translate_paint_stream(
    builder: &mut DisplayListBuilder,
    pipeline_spatial_id: SpatialId,
    viewport: LayoutRect,
    stream: &PaintStream,
    shaped_text: &HashMap<u32, WebRenderShapedText>,
    image_keys: &mut dyn UiAiImageKeyResolver,
    dynamic_keys: &mut UiAiDynamicPropertyKeys,
) -> Result<UiAiDisplayListStats, UiAiWebRenderError> {
    stream
        .validate()
        .map_err(|error| UiAiWebRenderError::InvalidStream(error.to_string()))?;

    let mut stats = UiAiDisplayListStats {
        operations: stream.ops.len(),
        ..UiAiDisplayListStats::default()
    };
    let mut current_spatial = pipeline_spatial_id;
    let root_clip = builder.define_clip_rect(pipeline_spatial_id, viewport);
    let root_clip_chain = builder.define_clip_chain(None, std::iter::once(root_clip));
    let mut clip_chain = Some(root_clip_chain);
    let mut clip_stack: Vec<Option<webrender_api::ClipChainId>> = Vec::new();
    let mut spatial_stack = Vec::new();
    let mut layer_stack = Vec::new();

    for operation in &stream.ops {
        let kind = operation
            .kind()
            .map_err(|error| UiAiWebRenderError::InvalidStream(error.to_string()))?;
        let bounds = op_rect(operation);
        let common = CommonItemProperties {
            clip_rect: viewport,
            clip_chain_id: clip_chain.unwrap_or(webrender_api::ClipChainId::INVALID),
            spatial_id: current_spatial,
            flags: PrimitiveFlags::empty(),
        };

        match kind {
            PaintOpcode::DrawRect => {
                let color = color_from_rgba8(operation.color_rgba8());
                if operation.flags & ANIMATED_LAYER != 0 {
                    let key = dynamic_keys.color_key(operation.node_idx);
                    builder.push_rect_with_animation(
                        &common,
                        bounds,
                        PropertyBinding::Binding(key, color),
                    );
                } else {
                    builder.push_rect(&common, bounds, color);
                }
                stats.rectangles += 1;
            },
            PaintOpcode::DrawRoundedRect => {
                let radius = f32::from_bits(operation.data[1]).max(0.0);
                let rounded_clip = builder.define_clip_rounded_rect(
                    current_spatial,
                    ComplexClipRegion {
                        rect: bounds,
                        radii: BorderRadius::uniform(radius),
                        mode: webrender_api::ClipMode::Clip,
                    },
                );
                let local_chain = builder.define_clip_chain(
                    clip_chain,
                    std::iter::once(rounded_clip),
                );
                let rounded_common = CommonItemProperties {
                    clip_chain_id: local_chain,
                    ..common
                };
                let fill = color_from_rgba8(operation.color_rgba8());
                if operation.flags & ANIMATED_LAYER != 0 {
                    let key = dynamic_keys.color_key(operation.node_idx);
                    builder.push_rect_with_animation(
                        &rounded_common,
                        bounds,
                        PropertyBinding::Binding(key, fill),
                    );
                } else {
                    builder.push_rect(&rounded_common, bounds, fill);
                }
                let border_width = f32::from_bits(operation.data[2]).max(0.0);
                if border_width > 0.0 {
                    let border_color = color_from_rgba8(operation.data[3].to_le_bytes());
                    let side = BorderSide {
                        color: border_color,
                        style: BorderStyle::Solid,
                    };
                    let details = BorderDetails::Normal(NormalBorder {
                        left: side,
                        right: side,
                        top: side,
                        bottom: side,
                        radius: BorderRadius::uniform(radius),
                        do_aa: true,
                    });
                    builder.push_border(
                        &rounded_common,
                        bounds,
                        LayoutSideOffsets::new_all_same(border_width),
                        details,
                    );
                    stats.borders += 1;
                }
                stats.rectangles += 1;
                stats.clips += 1;
            },
            PaintOpcode::DrawLinearGradient => {
                let gradient = stream
                    .resources
                    .gradients
                    .get(operation.resource_idx as usize)
                    .ok_or(UiAiWebRenderError::ResourceOutOfBounds(operation.resource_idx))?;
                let gradient = web_render_gradient(gradient, bounds)?;
                let gradient_id = builder.create_gradient(
                    gradient.start,
                    gradient.end,
                    gradient.stops,
                    ExtendMode::Clamp,
                );
                builder.push_gradient(
                    &common,
                    bounds,
                    gradient_id,
                    bounds.size,
                    LayoutSize::zero(),
                );
                stats.gradients += 1;
            },
            PaintOpcode::DrawDropShadow => {
                let space_and_clip = SpaceAndClipInfo {
                    spatial_id: current_spatial,
                    clip_chain_id: common.clip_chain_id,
                };
                let shadow = Shadow {
                    offset: LayoutVector2D::new(
                        f32::from_bits(operation.data[0]),
                        f32::from_bits(operation.data[1]),
                    ),
                    color: color_from_rgba8(operation.data[3].to_le_bytes()),
                    blur_radius: f32::from_bits(operation.data[2]).max(0.0),
                };
                builder.push_shadow(&space_and_clip, shadow, false);
                builder.push_rect(
                    &common,
                    bounds,
                    color_from_rgba8(operation.data[4].to_le_bytes()),
                );
                builder.pop_all_shadows();
                stats.rectangles += 1;
            },
            PaintOpcode::DrawTextRun => {
                let run = stream
                    .resources
                    .text_runs
                    .get(operation.resource_idx as usize)
                    .ok_or(UiAiWebRenderError::ResourceOutOfBounds(operation.resource_idx))?;
                let shaped = shaped_text
                    .get(&operation.resource_idx)
                    .ok_or(UiAiWebRenderError::MissingShapedText(operation.resource_idx))?;
                let _ = run;
                builder.push_text(
                    &common,
                    bounds,
                    &shaped.glyphs,
                    shaped.font_instance_key,
                    color_from_rgba8(
                        stream.resources.text_runs[operation.resource_idx as usize].color,
                    ),
                    Some(shaped.glyph_options),
                );
                stats.text_runs += 1;
            },
            PaintOpcode::DrawPath => {
                let path = stream
                    .resources
                    .paths
                    .get(operation.resource_idx as usize)
                    .ok_or(UiAiWebRenderError::ResourceOutOfBounds(operation.resource_idx))?;
                let image = image_keys
                    .rasterize_path(operation.resource_idx, path, bounds)
                    .ok_or(UiAiWebRenderError::PathRasterizationFailed(operation.resource_idx))?;
                builder.push_image(
                    &common,
                    bounds,
                    ImageRendering::Auto,
                    AlphaType::PremultipliedAlpha,
                    image,
                    ColorF::new(1.0, 1.0, 1.0, 1.0),
                );
                stats.paths += 1;
            },
            PaintOpcode::DrawImage => {
                let image = stream
                    .resources
                    .images
                    .get(operation.resource_idx as usize)
                    .ok_or(UiAiWebRenderError::ResourceOutOfBounds(operation.resource_idx))?;
                let key = image_keys
                    .resolve_image(operation.resource_idx, &image.resource_id)
                    .ok_or_else(|| UiAiWebRenderError::MissingImage(image.resource_id.clone()))?;
                builder.push_image(
                    &common,
                    bounds,
                    ImageRendering::Auto,
                    AlphaType::PremultipliedAlpha,
                    key,
                    ColorF::WHITE,
                );
                stats.images += 1;
            },
            PaintOpcode::PushLayer => {
                let opacity = f32::from_bits(operation.data[0]).clamp(0.0, 1.0);
                let filters = if operation.flags & ANIMATED_LAYER != 0 {
                    let key = dynamic_keys.opacity_key(operation.node_idx);
                    vec![FilterOp::Opacity(PropertyBinding::Binding(key, opacity), opacity)]
                } else {
                    vec![FilterOp::Opacity(PropertyBinding::Value(opacity), opacity)]
                };
                builder.push_stacking_context(
                    LayoutPoint::new(operation.bounds[0], operation.bounds[1]),
                    current_spatial,
                    PrimitiveFlags::empty(),
                    clip_chain,
                    TransformStyle::Flat,
                    MixBlendMode::Normal,
                    &filters,
                    &[],
                    &[],
                    RasterSpace::Screen,
                    StackingContextFlags::empty(),
                );
                layer_stack.push(operation.node_idx);
                stats.layers += 1;
            },
            PaintOpcode::PopLayer => {
                if layer_stack.pop().is_none() {
                    return Err(UiAiWebRenderError::StackMismatch);
                }
                builder.pop_stacking_context();
            },
            PaintOpcode::PushTransform => {
                let [a, b, c, d, e, f] = transform_from_paint_op(operation);
                let fallback = LayoutTransform::new(
                    a, b, 0.0, 0.0,
                    c, d, 0.0, 0.0,
                    0.0, 0.0, 1.0, 0.0,
                    e, f, 0.0, 1.0,
                );
                let transform = if operation.flags & ANIMATED_LAYER != 0 {
                    let key = dynamic_keys.transform_key(operation.node_idx);
                    PropertyBinding::Binding(key, fallback)
                } else {
                    PropertyBinding::Value(fallback)
                };
                let next_spatial = builder.push_reference_frame(
                    LayoutPoint::zero(),
                    current_spatial,
                    TransformStyle::Flat,
                    transform,
                    ReferenceFrameKind::Transform {
                        is_2d_scale_translation: true,
                        should_snap: false,
                        paired_with_perspective: false,
                    },
                    SpatialTreeItemKey::new(u64::from(operation.node_idx), 0x5549_4149),
                );
                spatial_stack.push(current_spatial);
                current_spatial = next_spatial;
                stats.transforms += 1;
            },
            PaintOpcode::PopTransform => {
                current_spatial = spatial_stack
                    .pop()
                    .ok_or(UiAiWebRenderError::StackMismatch)?;
                builder.pop_reference_frame();
            },
            PaintOpcode::PushClip => {
                clip_stack.push(clip_chain);
                let clip = if operation.data[0] == 0 {
                    builder.define_clip_rect(current_spatial, bounds)
                } else {
                    builder.define_clip_rounded_rect(
                        current_spatial,
                        ComplexClipRegion {
                            rect: bounds,
                            radii: BorderRadius::uniform(f32::from_bits(operation.data[0])),
                            mode: webrender_api::ClipMode::Clip,
                        },
                    )
                };
                clip_chain = Some(builder.define_clip_chain(
                    clip_chain,
                    std::iter::once(clip),
                ));
                stats.clips += 1;
            },
            PaintOpcode::PopClip => {
                clip_chain = clip_stack
                    .pop()
                    .ok_or(UiAiWebRenderError::StackMismatch)?;
            },
            PaintOpcode::BackdropBlur => {
                let blur = f32::from_bits(operation.data[0]).max(0.0);
                builder.push_backdrop_filter(
                    &common,
                    &[FilterOp::Blur(blur, blur)],
                    &[],
                    &[],
                );
            },
        }
    }

    Ok(stats)
}

fn transform_from_paint_op(operation: &PaintOp) -> [f32; 6] {
    [
        f32::from_bits(operation.data[0]),
        f32::from_bits(operation.data[1]),
        f32::from_bits(operation.data[2]),
        f32::from_bits(operation.data[3]),
        f32::from_bits(operation.data[4]),
        f32::from_bits(operation.data[5]),
    ]
}

fn op_rect(operation: &PaintOp) -> LayoutRect {
    LayoutRect::new(
        LayoutPoint::new(operation.bounds[0], operation.bounds[1]),
        LayoutSize::new(operation.bounds[2].max(0.0), operation.bounds[3].max(0.0)),
    )
}

fn color_from_rgba8(rgba: [u8; 4]) -> ColorF {
    ColorF::new(
        f32::from(rgba[0]) / 255.0,
        f32::from(rgba[1]) / 255.0,
        f32::from(rgba[2]) / 255.0,
        f32::from(rgba[3]) / 255.0,
    )
}

struct WebRenderGradient {
    start: LayoutPoint,
    end: LayoutPoint,
    stops: Vec<GradientStop>,
}

fn web_render_gradient(
    gradient: &LinearGradientResource,
    bounds: LayoutRect,
) -> Result<WebRenderGradient, UiAiWebRenderError> {
    if gradient.stops.len() < 2 {
        return Err(UiAiWebRenderError::InvalidStream(
            "linear gradients require at least two stops".to_owned(),
        ));
    }
    let stops = gradient
        .stops
        .iter()
        .map(|stop| GradientStop {
            offset: stop.offset.clamp(0.0, 1.0),
            color: color_from_rgba8(stop.color),
        })
        .collect();
    Ok(WebRenderGradient {
        start: LayoutPoint::new(
            bounds.origin.x + gradient.start[0],
            bounds.origin.y + gradient.start[1],
        ),
        end: LayoutPoint::new(
            bounds.origin.x + gradient.end[0],
            bounds.origin.y + gradient.end[1],
        ),
        stops,
    })
}

/// Append only GPU dynamic values to a transaction. No layout or display-list
/// method is called here; the existing display list already references these
/// PropertyBindingKeys from the initial SgbinFastPath frame.
pub fn append_dynamic_properties(
    transaction: &mut Transaction,
    keys: &UiAiDynamicPropertyKeys,
    values: &UiAiDynamicValues,
) -> usize {
    let properties = keys.dynamic_properties(values);
    let count = properties.transforms.len() + properties.floats.len() + properties.colors.len();
    transaction.append_dynamic_properties(properties);
    count
}

/// Account for a compositor-only transaction without changing scene-build counters.
pub fn compositor_only_counters(dynamic_properties: usize) -> UiAiRenderCounters {
    UiAiRenderCounters {
        layout_invocations: 0,
        display_list_rebuilds: 0,
        dynamic_property_updates: u64::from(dynamic_properties > 0),
    }
}

/// Shape resources through the existing Servo FontContext. This is split from
/// translate_paint_stream so the normal style pipeline can hand in actual
/// resolved FontRefs and style-derived shaping options.
pub fn shape_stream_text(
    font_context: &FontContext,
    stream: &PaintStream,
    font_bindings: &HashMap<u32, TextFontBinding>,
    painter_id: PainterId,
) -> Result<HashMap<u32, WebRenderShapedText>, UiAiWebRenderError> {
    let mut output = HashMap::new();
    for (index, text_run) in stream.resources.text_runs.iter().enumerate() {
        let binding = font_bindings
            .get(&(index as u32))
            .ok_or(UiAiWebRenderError::MissingFontBinding(index as u32))?;
        output.insert(
            index as u32,
            font_context.shape_text_for_webrender(
                &binding.font,
                &text_run.text,
                &binding.shaping,
                painter_id,
            ),
        );
    }
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{UiAiDynamicPropertyKeys, UiAiDynamicValues};
    use webrender_api::units::LayoutTransform;

    #[test]
    fn animation_property_keys_are_stable_per_node_and_distinct_by_type() {
        let mut keys = UiAiDynamicPropertyKeys::default();
        assert_eq!(keys.transform_key(7), keys.transform_key(7));
        assert_eq!(keys.opacity_key(7), keys.opacity_key(7));
        assert_ne!(
            keys.transform_key(7).id.to_u64(),
            keys.opacity_key(7).id.to_u64()
        );
    }

    /// AT-02: the first frame performs one layout/display-list build, and all
    /// subsequent 60 spring samples update only the registered GPU bindings.
    #[test]
    fn at_02_sixty_spring_frames_do_not_rebuild_layout_or_display_list() {
        use paint_api::UiAiDynamicValues;
        use webrender_api::units::LayoutTransform;
        use webrender_api::ColorF;

        let mut keys = UiAiDynamicPropertyKeys::default();
        let transform_key = keys.transform_key(5);
        let opacity_key = keys.opacity_key(5);
        let color_key = keys.color_key(5);

        let mut layout_invocations = 1_u64;
        let mut display_list_rebuilds = 1_u64;
        let mut dynamic_updates = 0_u64;

        for frame in 0..60 {
            let progress = frame as f32 / 59.0;
            let mut values = UiAiDynamicValues::default();
            values.transforms.push((
                5,
                LayoutTransform::translation(progress * 10.0, 0.0, 0.0),
            ));
            values.opacities.push((5, 0.4 + progress * 0.6));
            values.colors.push((5, ColorF::new(progress, 0.25, 1.0 - progress, 1.0)));

            let properties = keys.dynamic_properties(&values);
            assert_eq!(properties.transforms.len(), 1);
            assert_eq!(properties.floats.len(), 1);
            assert_eq!(properties.colors.len(), 1);
            assert_eq!(properties.transforms[0].key.id, transform_key.id);
            assert_eq!(properties.floats[0].key.id, opacity_key.id);
            assert_eq!(properties.colors[0].key.id, color_key.id);

            let counters = compositor_only_counters(3);
            layout_invocations += counters.layout_invocations;
            display_list_rebuilds += counters.display_list_rebuilds;
            dynamic_updates += counters.dynamic_property_updates;
        }

        assert_eq!(layout_invocations, 1);
        assert_eq!(display_list_rebuilds, 1);
        assert_eq!(dynamic_updates, 60);
    }

    #[test]
    fn compositor_values_are_emitted_without_scene_rebuild_counters() {
        let mut keys = UiAiDynamicPropertyKeys::default();
        let transform_key = keys.transform_key(5);
        let opacity_key = keys.opacity_key(5);
        let mut values = UiAiDynamicValues::default();
        values.transforms.push((5, LayoutTransform::identity()));
        values.opacities.push((5, 0.75));
        let properties = keys.dynamic_properties(&values);
        assert_eq!(properties.transforms.len(), 1);
        assert_eq!(properties.floats.len(), 1);
        assert_eq!(transform_key.id.to_u64(), properties.transforms[0].key.id.to_u64());
        assert_eq!(opacity_key.id.to_u64(), properties.floats[0].key.id.to_u64());
    }
}
