//! Pure-Rust paginated PDF writer for the fixed-width UIAI PaintOp stream.
//!
//! The writer emits A4 vector pages and a minimal PDF 1.7 object graph. Image
//! PaintOps require decoded pixel data from the caller's image-resource layer;
//! the safe core never invents or silently substitutes an image.

use std::fmt::Write as FmtWrite;

use crate::paint_emitter::{
    LinearGradientResource, PaintOpcode, PaintOp, PaintResources, PaintStream,
    PaintStreamError, PathCommand, PathResource,
};

/// A4 page width in PDF points.
pub const A4_WIDTH_PT: f32 = 595.0;
/// A4 page height in PDF points.
pub const A4_HEIGHT_PT: f32 = 842.0;
/// CSS px to PDF point scale.
pub const CSS_PX_TO_PT: f32 = 0.75;
/// Safety limit that prevents hostile coordinates from forcing unbounded page allocations.
pub const MAX_PDF_PAGES: usize = 10_000;

/// PDF emission error.
#[derive(Debug)]
pub enum PdfError {
    /// Paint stream validation failed.
    InvalidPaintStream(PaintStreamError),
    /// An image resource has no decoded pixel payload in the PDF adapter.
    ImagePayloadUnavailable(u32),
    /// A referenced paint resource is invalid.
    InvalidResource(&'static str),
    /// PDF output exceeded its supported page/object range.
    TooManyObjects,
    /// The document would require more than the configured maximum page count.
    TooManyPages,
}

impl std::fmt::Display for PdfError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{self:?}")
    }
}

impl std::error::Error for PdfError {}

impl From<PaintStreamError> for PdfError {
    fn from(error: PaintStreamError) -> Self {
        Self::InvalidPaintStream(error)
    }
}

/// Emit a valid multipage A4 PDF from a fixed-width paint stream.
///
/// Each operation is assigned to the page containing its top edge. Geometry is
/// converted from CSS logical pixels to PDF points. Vector paths, text, axial
/// gradients and solid primitives remain vector PDF operators.
pub fn emit_paginated_pdf_pages(
    ops: &[PaintOp],
    resources: &PaintResources,
) -> Result<Vec<u8>, PdfError> {
    let stream = PaintStream {
        ops: ops.to_vec(),
        resources: resources.clone(),
    };
    stream.validate()?;
    let page_operations = paginate_ops(ops)?;
    write_pdf(&page_operations, resources)
}

/// Convenience overload accepting a complete PaintStream.
pub fn emit_paint_stream_pdf(stream: &PaintStream) -> Result<Vec<u8>, PdfError> {
    emit_paginated_pdf_pages(&stream.ops, &stream.resources)
}

fn paginate_ops(ops: &[PaintOp]) -> Result<Vec<Vec<PaintOp>>, PdfError> {
    // Scope operations are not assigned to a page by their own coordinates.
    // Instead, each page gets a balanced copy of the scopes active around the
    // drawing operations that belong to that page.
    let mut page_count = 1_usize;
    for operation in ops {
        let kind = operation.kind()?;
        if matches!(
            kind,
            PaintOpcode::PushLayer
                | PaintOpcode::PopLayer
                | PaintOpcode::PushTransform
                | PaintOpcode::PopTransform
                | PaintOpcode::PushClip
                | PaintOpcode::PopClip
        ) {
            continue;
        }

        let top_pt = operation.bounds[1].max(0.0) * CSS_PX_TO_PT;
        if !top_pt.is_finite() {
            return Err(PdfError::TooManyPages);
        }
        let page_number = (top_pt / A4_HEIGHT_PT).floor();
        if page_number >= MAX_PDF_PAGES as f32 {
            return Err(PdfError::TooManyPages);
        }
        page_count = page_count.max(page_number as usize + 1);
    }

    let mut pages = vec![Vec::new(); page_count];
    let mut active_scopes: Vec<(usize, PaintOp)> = Vec::new();
    let mut page_scopes: Vec<Vec<(usize, PaintOp)>> = vec![Vec::new(); page_count];

    for (operation_index, operation) in ops.iter().enumerate() {
        let kind = operation.kind()?;
        match kind {
            PaintOpcode::PushLayer
            | PaintOpcode::PushTransform
            | PaintOpcode::PushClip => {
                active_scopes.push((operation_index, *operation));
            },
            PaintOpcode::PopLayer | PaintOpcode::PopTransform | PaintOpcode::PopClip => {
                let expected_push = match kind {
                    PaintOpcode::PopLayer => PaintOpcode::PushLayer,
                    PaintOpcode::PopTransform => PaintOpcode::PushTransform,
                    PaintOpcode::PopClip => PaintOpcode::PushClip,
                    _ => unreachable!(),
                };
                if active_scopes
                    .last()
                    .and_then(|(_, push)| push.kind().ok())
                    != Some(expected_push)
                {
                    return Err(PdfError::InvalidResource("unbalanced paint scope"));
                }
                active_scopes.pop();
            },
            _ => {
                let top_pt = operation.bounds[1].max(0.0) * CSS_PX_TO_PT;
                let page_index = (top_pt / A4_HEIGHT_PT).floor() as usize;
                let page_open_scopes = &mut page_scopes[page_index];

                // Keep the longest shared prefix of the source scope stack and
                // this page's currently open scope stack. Close scopes that
                // ended in the source stream, then open scopes that span into
                // this page. The source stream remains in original paint order.
                let common_prefix = page_open_scopes
                    .iter()
                    .zip(active_scopes.iter())
                    .take_while(|((page_index, _), (active_index, _))| {
                        page_index == active_index
                    })
                    .count();

                while page_open_scopes.len() > common_prefix {
                    let (_, push) = page_open_scopes.pop().expect("scope length checked");
                    pages[page_index].push(scope_pop_for(push)?);
                }
                for scope in active_scopes.iter().skip(common_prefix) {
                    pages[page_index].push(scope.1);
                    page_open_scopes.push(*scope);
                }
                pages[page_index].push(*operation);
            },
        }
    }

    // Every page must have a self-contained graphics state. This is required
    // when a transform/layer/clip in the original stream spans a page break.
    for page_index in 0..page_count {
        while let Some((_, push)) = page_scopes[page_index].pop() {
            pages[page_index].push(scope_pop_for(push)?);
        }
    }

    Ok(pages)
}

fn scope_pop_for(push: PaintOp) -> Result<PaintOp, PdfError> {
    let mut pop = push;
    pop.opcode = match push.kind()? {
        PaintOpcode::PushLayer => PaintOpcode::PopLayer as u32,
        PaintOpcode::PushTransform => PaintOpcode::PopTransform as u32,
        PaintOpcode::PushClip => PaintOpcode::PopClip as u32,
        _ => return Err(PdfError::InvalidResource("expected paint scope push")),
    };
    Ok(pop)
}

#[derive(Default)]
struct PdfObjects {
    values: Vec<Vec<u8>>,
}

impl PdfObjects {
    fn new() -> Self {
        Self {
            values: vec![Vec::new()],
        }
    }

    fn reserve(&mut self) -> Result<usize, PdfError> {
        if self.values.len() >= 9_999_999 {
            return Err(PdfError::TooManyObjects);
        }
        self.values.push(Vec::new());
        Ok(self.values.len() - 1)
    }

    fn set(&mut self, id: usize, value: Vec<u8>) {
        self.values[id] = value;
    }

    fn push(&mut self, value: Vec<u8>) -> Result<usize, PdfError> {
        let id = self.reserve()?;
        self.set(id, value);
        Ok(id)
    }

    fn push_text(&mut self, value: String) -> Result<usize, PdfError> {
        self.push(value.into_bytes())
    }
}

#[derive(Clone, Copy)]
struct ShadingReference {
    object_id: usize,
}

fn write_pdf(
    pages: &[Vec<PaintOp>],
    resources: &PaintResources,
) -> Result<Vec<u8>, PdfError> {
    let mut objects = PdfObjects::new();

    let catalog_id = objects.reserve()?;
    let pages_id = objects.reserve()?;
    let font_id = objects.push_text(
        "<< /Type /Font /Subtype /Type1 /BaseFont /Helvetica /Encoding /WinAnsiEncoding >>"
            .to_owned(),
    )?;

    let mut shading_refs = Vec::with_capacity(resources.gradients.len());
    for gradient in &resources.gradients {
        shading_refs.push(build_axial_shading(&mut objects, gradient)?);
    }

    let mut page_ids = Vec::with_capacity(pages.len());
    for (page_index, operations) in pages.iter().enumerate() {
        let content = emit_page_content(operations, resources, page_index)?;
        let content_id = objects.push(stream_object(&content))?;
        let mut shading_dictionary = String::new();
        if !shading_refs.is_empty() {
            shading_dictionary.push_str(" /Shading <<");
            for (index, shading) in shading_refs.iter().enumerate() {
                let _ = write!(shading_dictionary, " /Sh{index} {} 0 R", shading.object_id);
            }
            shading_dictionary.push_str(" >>");
        }
        let resources_dictionary = format!(
            "<< /Font << /F1 {font_id} 0 R >>{shading_dictionary} >>"
        );
        let page = format!(
            "<< /Type /Page /Parent {pages_id} 0 R /MediaBox [0 0 {A4_WIDTH_PT} {A4_HEIGHT_PT}] /Resources {resources_dictionary} /Contents {content_id} 0 R >>"
        );
        page_ids.push(objects.push_text(page)?);
    }

    let kids = page_ids
        .iter()
        .map(|id| format!("{id} 0 R"))
        .collect::<Vec<_>>()
        .join(" ");
    objects.set(
        pages_id,
        format!(
            "<< /Type /Pages /Count {} /Kids [{kids}] >>",
            page_ids.len()
        )
        .into_bytes(),
    );
    objects.set(
        catalog_id,
        format!("<< /Type /Catalog /Pages {pages_id} 0 R >>").into_bytes(),
    );

    serialize_pdf(&objects, catalog_id)
}

fn build_axial_shading(
    objects: &mut PdfObjects,
    gradient: &LinearGradientResource,
) -> Result<ShadingReference, PdfError> {
    if gradient.stops.len() < 2
        || gradient.stops.iter().any(|stop| {
            !stop.offset.is_finite() || !(0.0..=1.0).contains(&stop.offset)
        })
        || gradient
            .stops
            .windows(2)
            .any(|pair| pair[0].offset > pair[1].offset)
        || gradient.start.iter().chain(gradient.end.iter()).any(|x| !x.is_finite())
    {
        return Err(PdfError::InvalidResource("invalid linear gradient"));
    }

    let mut function_ids = Vec::new();
    for pair in gradient.stops.windows(2) {
        let c0 = rgb_components(pair[0].color);
        let c1 = rgb_components(pair[1].color);
        let function = format!(
            "<< /FunctionType 2 /Domain [0 1] /C0 [{:.6} {:.6} {:.6}] /C1 [{:.6} {:.6} {:.6}] /N 1 >>",
            c0[0], c0[1], c0[2], c1[0], c1[1], c1[2]
        );
        function_ids.push(objects.push_text(function)?);
    }

    let function_reference = if function_ids.len() == 1 {
        function_ids[0]
    } else {
        let bounds = gradient.stops[1..gradient.stops.len() - 1]
            .iter()
            .map(|stop| format!("{:.6}", stop.offset))
            .collect::<Vec<_>>()
            .join(" ");
        let encode = std::iter::repeat_n("0 1", function_ids.len())
            .collect::<Vec<_>>()
            .join(" ");
        let functions = function_ids
            .iter()
            .map(|id| format!("{id} 0 R"))
            .collect::<Vec<_>>()
            .join(" ");
        objects.push_text(format!(
            "<< /FunctionType 3 /Domain [0 1] /Functions [{functions}] /Bounds [{bounds}] /Encode [{encode}] >>"
        ))?
    };

    let shading = format!(
        "<< /ShadingType 2 /ColorSpace /DeviceRGB /Coords [{:.6} {:.6} {:.6} {:.6}] /Domain [0 1] /Function {function_reference} 0 R /Extend [true true] >>",
        gradient.start[0] * CSS_PX_TO_PT,
        gradient.start[1] * CSS_PX_TO_PT,
        gradient.end[0] * CSS_PX_TO_PT,
        gradient.end[1] * CSS_PX_TO_PT
    );
    Ok(ShadingReference {
        object_id: objects.push_text(shading)?,
    })
}

fn emit_page_content(
    operations: &[PaintOp],
    resources: &PaintResources,
    page_index: usize,
) -> Result<Vec<u8>, PdfError> {
    let mut output = String::new();
    let page_origin = page_index as f32 * A4_HEIGHT_PT;
    let mut stack_depth = 0_usize;

    for operation in operations {
        let kind = operation.kind()?;
        let x = operation.bounds[0] * CSS_PX_TO_PT;
        let y_top = operation.bounds[1] * CSS_PX_TO_PT - page_origin;
        let width = operation.bounds[2] * CSS_PX_TO_PT;
        let height = operation.bounds[3] * CSS_PX_TO_PT;
        let y = A4_HEIGHT_PT - y_top - height;

        match kind {
            PaintOpcode::DrawRect => {
                let color = rgb_components(operation.color_rgba8());
                let _ = writeln!(
                    output,
                    "{:.6} {:.6} {:.6} rg {:.6} {:.6} {:.6} {:.6} re f",
                    color[0], color[1], color[2], x, y, width, height
                );
            },
            PaintOpcode::DrawRoundedRect => {
                let color = rgb_components(operation.color_rgba8());
                let radius = f32::from_bits(operation.data[1])
                    .max(0.0)
                    .min(width.min(height) / 2.0);
                let _ = writeln!(
                    output,
                    "{:.6} {:.6} {:.6} rg",
                    color[0], color[1], color[2]
                );
                emit_rounded_rect(&mut output, x, y, width, height, radius);
            },
            PaintOpcode::DrawLinearGradient => {
                if operation.resource_idx as usize >= resources.gradients.len() {
                    return Err(PdfError::InvalidResource("gradient resource index"));
                }
                let _ = writeln!(output, "q {:.6} {:.6} {:.6} {:.6} re W n /Sh{} sh Q",
                    x, y, width, height, operation.resource_idx);
            },
            PaintOpcode::DrawDropShadow => {
                let dx = f32::from_bits(operation.data[0]) * CSS_PX_TO_PT;
                let dy = f32::from_bits(operation.data[1]) * CSS_PX_TO_PT;
                // The PaintOp stores shadow RGBA in data[3] and foreground
                // RGBA in data[4]. data[0] is the x-offset, not a colour.
                let shadow_color = rgb_components(operation.data[3].to_le_bytes());
                let foreground_color = rgb_components(operation.data[4].to_le_bytes());
                let _blur_radius = f32::from_bits(operation.data[2]).max(0.0);
                let _ = writeln!(
                    output,
                    "{:.6} {:.6} {:.6} rg {:.6} {:.6} {:.6} {:.6} re f",
                    shadow_color[0],
                    shadow_color[1],
                    shadow_color[2],
                    x + dx,
                    y - dy,
                    width,
                    height
                );
                let _ = writeln!(
                    output,
                    "{:.6} {:.6} {:.6} rg {:.6} {:.6} {:.6} {:.6} re f",
                    foreground_color[0],
                    foreground_color[1],
                    foreground_color[2],
                    x,
                    y,
                    width,
                    height
                );
            },
            PaintOpcode::DrawTextRun => {
                let Some(run) = resources.text_runs.get(operation.resource_idx as usize) else {
                    return Err(PdfError::InvalidResource("text resource index"));
                };
                let color = rgb_components(run.color);
                let size = (run.font_size * CSS_PX_TO_PT).max(0.1);
                let baseline = A4_HEIGHT_PT - y_top - size;
                let text = pdf_literal_string(&run.text);
                let _ = writeln!(
                    output,
                    "BT /F1 {:.4} Tf {:.6} {:.6} {:.6} rg 1 0 0 1 {:.6} {:.6} Tm {text} Tj ET",
                    size, color[0], color[1], color[2], x, baseline
                );
            },
            PaintOpcode::DrawPath => {
                let Some(path) = resources.paths.get(operation.resource_idx as usize) else {
                    return Err(PdfError::InvalidResource("path resource index"));
                };
                emit_path(&mut output, path, x, y_top, width, height);
            },
            PaintOpcode::DrawImage => {
                return Err(PdfError::ImagePayloadUnavailable(operation.resource_idx));
            },
            PaintOpcode::PushLayer
            | PaintOpcode::PushTransform
            | PaintOpcode::PushClip => {
                output.push_str("q\n");
                stack_depth += 1;
                if kind == PaintOpcode::PushClip {
                    let _ = writeln!(output, "{x:.6} {y:.6} {width:.6} {height:.6} re W n");
                }
                if kind == PaintOpcode::PushTransform {
                    let a = f32::from_bits(operation.data[0]);
                    let b = f32::from_bits(operation.data[1]);
                    let c = f32::from_bits(operation.data[2]);
                    let d = f32::from_bits(operation.data[3]);
                    let e = f32::from_bits(operation.data[4]) * CSS_PX_TO_PT;
                    let f = f32::from_bits(operation.data[5]) * CSS_PX_TO_PT;
                    let _ = writeln!(output, "{a:.6} {b:.6} {c:.6} {d:.6} {e:.6} {f:.6} cm");
                }
            },
            PaintOpcode::PopLayer | PaintOpcode::PopTransform | PaintOpcode::PopClip => {
                if stack_depth == 0 {
                    return Err(PdfError::InvalidResource("unbalanced PDF graphics state"));
                }
                output.push_str("Q\n");
                stack_depth -= 1;
            },
            PaintOpcode::BackdropBlur => {
                // PDF has no interoperable backdrop-filter primitive; keep the
                // stream valid and leave the underlying vector content unchanged.
            },
        }
    }

    if stack_depth != 0 {
        return Err(PdfError::InvalidResource("unclosed PDF graphics state"));
    }
    Ok(output.into_bytes())
}

fn emit_rounded_rect(
    output: &mut String,
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    radius: f32,
) {
    if radius <= 0.0 {
        let _ = writeln!(output, "{x:.6} {y:.6} {width:.6} {height:.6} re f");
        return;
    }
    let k = 0.552_284_8 * radius;
    let right = x + width;
    let top = y + height;
    let _ = writeln!(output, "{:.6} {:.6} m", x + radius, y);
    let _ = writeln!(output, "{:.6} {:.6} l", right - radius, y);
    let _ = writeln!(
        output,
        "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} c",
        right - radius + k, y, right, y + radius - k, right, y + radius
    );
    let _ = writeln!(output, "{:.6} {:.6} l", right, top - radius);
    let _ = writeln!(
        output,
        "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} c",
        right, top - radius + k, right - radius + k, top, right - radius, top
    );
    let _ = writeln!(output, "{:.6} {:.6} l", x + radius, top);
    let _ = writeln!(
        output,
        "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} c",
        x + radius - k, top, x, top - radius + k, x, top - radius
    );
    let _ = writeln!(output, "{:.6} {:.6} l", x, y + radius);
    let _ = writeln!(
        output,
        "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} c h f",
        x, y + radius - k, x + radius - k, y, x + radius, y
    );
}

fn emit_path(output: &mut String, path: &PathResource, x: f32, y_top: f32, width: f32, height: f32) {
    let color = rgb_components(path.color);
    let _ = writeln!(output, "{:.6} {:.6} {:.6} rg", color[0], color[1], color[2]);
    for command in &path.commands {
        match *command {
            PathCommand::MoveTo(px, py) => {
                let _ = writeln!(output, "{:.6} {:.6} m", x + px * CSS_PX_TO_PT, A4_HEIGHT_PT - y_top - py * CSS_PX_TO_PT);
            },
            PathCommand::LineTo(px, py) => {
                let _ = writeln!(output, "{:.6} {:.6} l", x + px * CSS_PX_TO_PT, A4_HEIGHT_PT - y_top - py * CSS_PX_TO_PT);
            },
            PathCommand::CurveTo(x1, y1, x2, y2, x3, y3) => {
                let _ = writeln!(
                    output,
                    "{:.6} {:.6} {:.6} {:.6} {:.6} {:.6} c",
                    x + x1 * CSS_PX_TO_PT,
                    A4_HEIGHT_PT - y_top - y1 * CSS_PX_TO_PT,
                    x + x2 * CSS_PX_TO_PT,
                    A4_HEIGHT_PT - y_top - y2 * CSS_PX_TO_PT,
                    x + x3 * CSS_PX_TO_PT,
                    A4_HEIGHT_PT - y_top - y3 * CSS_PX_TO_PT
                );
            },
            PathCommand::Close => output.push_str("h\n"),
        }
    }
    let _ = (width, height);
    output.push_str("f\n");
}

fn rgb_components(color: [u8; 4]) -> [f32; 3] {
    [
        f32::from(color[0]) / 255.0,
        f32::from(color[1]) / 255.0,
        f32::from(color[2]) / 255.0,
    ]
}

fn pdf_literal_string(value: &str) -> String {
    let mut output = String::new();
    output.push('(');
    for character in value.chars() {
        let code = u32::from(character);
        match code {
            0x20..=0x7e => {
                if matches!(character, '(' | ')' | '\\') {
                    output.push('\\');
                }
                output.push(character);
            },
            0xa0..=0xff => {
                let _ = write!(output, "\\{:03o}", code);
            },
            _ => output.push('?'),
        }
    }
    output.push(')');
    output
}

fn stream_object(data: &[u8]) -> Vec<u8> {
    let mut object = format!("<< /Length {} >>\nstream\n", data.len()).into_bytes();
    object.extend_from_slice(data);
    object.extend_from_slice(b"\nendstream");
    object
}

fn serialize_pdf(objects: &PdfObjects, root_id: usize) -> Result<Vec<u8>, PdfError> {
    let mut output = b"%PDF-1.7\n%\xE2\xE3\xCF\xD3\n".to_vec();
    let mut offsets = vec![0_u64; objects.values.len()];

    for (id, object) in objects.values.iter().enumerate().skip(1) {
        offsets[id] = output.len() as u64;
        output.extend_from_slice(format!("{id} 0 obj\n").as_bytes());
        output.extend_from_slice(object);
        output.extend_from_slice(b"\nendobj\n");
    }

    let xref_offset = output.len() as u64;
    output.extend_from_slice(format!("xref\n0 {}\n", objects.values.len()).as_bytes());
    output.extend_from_slice(b"0000000000 65535 f \n");
    for offset in offsets.iter().skip(1) {
        if *offset > 9_999_999_999 {
            return Err(PdfError::TooManyObjects);
        }
        output.extend_from_slice(format!("{offset:010} 00000 n \n").as_bytes());
    }
    output.extend_from_slice(
        format!(
            "trailer\n<< /Size {} /Root {root_id} 0 R >>\nstartxref\n{xref_offset}\n%%EOF\n",
            objects.values.len()
        )
        .as_bytes(),
    );
    Ok(output)
}

#[cfg(test)]
mod tests {
    use super::{A4_HEIGHT_PT, emit_paginated_pdf_pages};
    use crate::paint_emitter::{
        PaintOp, PaintOpcode, PaintResources, PaintStream, TextRunResource,
    };

    #[test]
    fn at_16_emits_valid_multipage_a4_pdf() {
        let mut first = PaintOp::new(
            PaintOpcode::DrawRect,
            0,
            1,
            0,
            [20.0, 20.0, 160.0, 80.0],
        );
        first.set_color_rgba8([30, 80, 180, 255]);
        let text = PaintOp::new(
            PaintOpcode::DrawTextRun,
            0,
            2,
            0,
            [20.0, 1200.0, 300.0, 32.0],
        );
        let resources = PaintResources {
            text_runs: vec![TextRunResource {
                text: "UIAI multipage".to_owned(),
                font_size: 18.0,
                font_family: "sans-serif".to_owned(),
                font_weight: 400,
                color: [0, 0, 0, 255],
            }],
            ..PaintResources::default()
        };
        let pdf = emit_paginated_pdf_pages(&[first, text], &resources).expect("PDF");
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.starts_with("%PDF-1.7"));
        assert_eq!(text.matches("/Type /Page ").count(), 2);
        assert!(text.contains(&format!("/MediaBox [0 0 595 842]")));
        assert!(text.contains("startxref"));
        assert!(text.ends_with("%%EOF\n"));
        assert!(A4_HEIGHT_PT > 800.0);
    }

    #[test]
    fn multipage_scope_is_reopened_and_balanced_on_each_page() {
        let mut layer = PaintOp::new(
            PaintOpcode::PushLayer,
            0,
            1,
            0,
            [0.0, 0.0, 0.0, 0.0],
        );
        layer.data[0] = 0.8_f32.to_bits();

        let mut first_page = PaintOp::new(
            PaintOpcode::DrawRect,
            0,
            1,
            0,
            [20.0, 20.0, 80.0, 40.0],
        );
        first_page.set_color_rgba8([30, 80, 180, 255]);

        let second_page = PaintOp::new(
            PaintOpcode::DrawTextRun,
            0,
            2,
            0,
            [20.0, 1200.0, 300.0, 32.0],
        );
        let close_layer = PaintOp::new(
            PaintOpcode::PopLayer,
            0,
            1,
            0,
            [0.0, 0.0, 0.0, 0.0],
        );
        let resources = PaintResources {
            text_runs: vec![TextRunResource {
                text: "scope continues on page two".to_owned(),
                font_size: 18.0,
                font_family: "sans-serif".to_owned(),
                font_weight: 400,
                color: [0, 0, 0, 255],
            }],
            ..PaintResources::default()
        };

        let pdf = emit_paginated_pdf_pages(
            &[layer, first_page, second_page, close_layer],
            &resources,
        )
        .expect("cross-page layer must become two balanced page-local scopes");
        let text = String::from_utf8_lossy(&pdf);
        assert_eq!(text.matches("/Type /Page ").count(), 2);
        assert_eq!(text.matches("q\n").count(), 2);
        assert_eq!(text.matches("Q\n").count(), 2);
    }

    #[test]
    fn drop_shadow_uses_distinct_shadow_and_foreground_colours() {
        let mut shadow = PaintOp::new(
            PaintOpcode::DrawDropShadow,
            0,
            4,
            0,
            [10.0, 20.0, 40.0, 30.0],
        );
        shadow.data[0] = 3.0_f32.to_bits();
        shadow.data[1] = 4.0_f32.to_bits();
        shadow.data[2] = 6.0_f32.to_bits();
        shadow.data[3] = u32::from_le_bytes([128, 64, 32, 255]);
        shadow.data[4] = u32::from_le_bytes([255, 0, 0, 255]);

        let pdf = emit_paginated_pdf_pages(&[shadow], &PaintResources::default())
            .expect("drop shadow PDF");
        let text = String::from_utf8_lossy(&pdf);
        assert!(text.contains("0.501961 0.250980 0.125490 rg"));
        assert!(text.contains("1.000000 0.000000 0.000000 rg"));
    }

    #[test]
    fn image_without_decoded_pixels_is_a_reported_error_not_a_fake_vector() {
        let image = PaintOp::new(
            PaintOpcode::DrawImage,
            0,
            7,
            0,
            [0.0, 0.0, 40.0, 40.0],
        );
        assert!(emit_paginated_pdf_pages(&[image], &PaintResources::default()).is_err());
    }

    #[test]
    fn complete_stream_pdf_overload_uses_same_writer() {
        let stream = PaintStream::default();
        let pdf = super::emit_paint_stream_pdf(&stream).expect("empty page PDF");
        assert!(pdf.starts_with(b"%PDF-1.7"));
    }
}
