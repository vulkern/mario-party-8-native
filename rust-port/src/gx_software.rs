// SPDX-License-Identifier: GPL-3.0-or-later
//! Diagnostic GX renderer for unlit triangles, strips, fans, and quads.

use crate::{
    gx_framebuffer::quantize_rgba6,
    gx_tev::{GxTevError, GxTevProgram, GxTevRegisters},
    gx_texture::{GxTexCoord, GxTexture, GxTextureError},
    gx_vertex::{GxDraw, GxDrawSink, GxRenderTarget, GxTopology, GxVertex},
};

const MAX_DEPTH: u32 = 0xff_ffff;
const BOTH_FIELDS: u32 = 3;
const CULL_SHIFT: u32 = 14;
const CULL_MASK: u32 = 3 << CULL_SHIFT;
const CULL_BACK: u32 = 1;
const CULL_FRONT: u32 = 2;
const EARLY_DEPTH: u32 = 1 << 6;

/// Opt-in renderer for the RGB8 or RGBA6 Z24 EFB and up to two ordinary TEV stages.
/// Uses pixel-center coverage and rejects state outside its supported subset.
#[derive(Default)]
pub struct GxSoftwareRenderer {
    vertices: Vec<ClipVertex>,
}

#[derive(Clone, Copy)]
struct ClipVertex {
    position: [f64; 4],
    color: [f64; 4],
    uv: [[f64; 2]; 2],
}

// The GX clip volume is -w <= x,y <= w and -w <= z <= 0.
const CLIP_PLANES: [[f64; 4]; 6] = [
    [1.0, 0.0, 0.0, 1.0],
    [-1.0, 0.0, 0.0, 1.0],
    [0.0, 1.0, 0.0, 1.0],
    [0.0, -1.0, 0.0, 1.0],
    [0.0, 0.0, 1.0, 1.0],
    [0.0, 0.0, -1.0, 0.0],
];

const MAX_CLIPPED_VERTICES: usize = 3 + CLIP_PLANES.len();

impl ClipVertex {
    fn plane_distance(self, plane: [f64; 4]) -> f64 {
        self.position
            .into_iter()
            .zip(plane)
            .map(|(coordinate, coefficient)| coordinate * coefficient)
            .sum()
    }

    fn outcode(self) -> u8 {
        let [x, y, z, w] = self.position;
        // Transformed positions are finite. These comparisons classify their signs
        // against the same planes without evaluating all the zero coefficients.
        u8::from(x < -w)
            | (u8::from(x > w) << 1)
            | (u8::from(y < -w) << 2)
            | (u8::from(y > w) << 3)
            | (u8::from(z < -w) << 4)
            | (u8::from(z > 0.0) << 5)
    }

    fn intersection(self, other: Self, distance: f64, other_distance: f64) -> Self {
        // Symmetric weights keep a shared edge consistent in either direction.
        let left_weight = other_distance.abs();
        let right_weight = distance.abs();
        let sum = left_weight + right_weight;
        let lerp = |left, right| (left * left_weight + right * right_weight) / sum;
        Self {
            position: std::array::from_fn(|i| lerp(self.position[i], other.position[i])),
            color: std::array::from_fn(|i| lerp(self.color[i], other.color[i])),
            uv: std::array::from_fn(|slot| {
                std::array::from_fn(|axis| lerp(self.uv[slot][axis], other.uv[slot][axis]))
            }),
        }
    }
}

#[derive(Clone, Copy)]
struct ScreenVertex {
    x: f64,
    y: f64,
    depth: f64,
    reciprocal_w: f64,
    color: [f64; 4],
    uv: [[f64; 2]; 2],
}

struct RasterSource {
    channel: usize,
    material: [u8; 4],
    vertex_rgb: bool,
    vertex_alpha: bool,
}

struct RasterTexture<'a> {
    coordinate: usize,
    image: GxTexture<'a>,
}

#[derive(Clone, Copy)]
enum Compare {
    Never,
    Less,
    Equal,
    LessEqual,
    Greater,
    NotEqual,
    GreaterEqual,
    Always,
}

impl Compare {
    fn from_bits(bits: u32) -> Self {
        match bits & 7 {
            0 => Self::Never,
            1 => Self::Less,
            2 => Self::Equal,
            3 => Self::LessEqual,
            4 => Self::Greater,
            5 => Self::NotEqual,
            6 => Self::GreaterEqual,
            _ => Self::Always,
        }
    }

    fn test(self, value: u32, reference: u32) -> bool {
        match self {
            Self::Never => false,
            Self::Less => value < reference,
            Self::Equal => value == reference,
            Self::LessEqual => value <= reference,
            Self::Greater => value > reference,
            Self::NotEqual => value != reference,
            Self::GreaterEqual => value >= reference,
            Self::Always => true,
        }
    }
}

struct AlphaTest {
    references: [u8; 2],
    compares: [Compare; 2],
    logic: u32,
}

impl AlphaTest {
    fn from_bp(word: u32) -> Self {
        Self {
            references: [word as u8, (word >> 8) as u8],
            compares: [
                Compare::from_bits(word >> 16),
                Compare::from_bits(word >> 19),
            ],
            logic: (word >> 22) & 3,
        }
    }

    fn passes(&self, alpha: u8) -> bool {
        let [a, b] = std::array::from_fn(|index| {
            self.compares[index].test(u32::from(alpha), u32::from(self.references[index]))
        });
        match self.logic {
            0 => a && b,
            1 => a || b,
            2 => a ^ b,
            _ => a == b,
        }
    }
}

#[derive(Clone, Copy)]
enum ColorBlend {
    Replace,
    SourceAlpha,
    AdditiveSourceAlpha,
}

impl ColorBlend {
    fn from_bp(word: u32) -> Result<Self, &'static str> {
        if word & ((1 << 1) | (1 << 11)) != 0 {
            return Err("GX software subtractive blend or logic operation");
        }
        if word & 1 == 0 {
            return Ok(Self::Replace);
        }
        let source = (word >> 8) & 7;
        let destination = (word >> 5) & 7;
        match (source, destination) {
            (4, 5) => Ok(Self::SourceAlpha),
            (4, 1) => Ok(Self::AdditiveSourceAlpha),
            _ => Err("GX software unsupported blend factors"),
        }
    }

    fn rgba(self, source: [u8; 4], destination: [u8; 4]) -> [u8; 4] {
        // GX expands 8-bit factors to 0..=256 by adding their high bit,
        // then truncates and saturates the weighted sum.
        let expand = |value: u8| u32::from(value) + u32::from(value >> 7);
        let dst_factor = match self {
            Self::Replace => return source,
            Self::SourceAlpha => expand(255 - source[3]),
            Self::AdditiveSourceAlpha => 256,
        };
        let src_factor = expand(source[3]);
        std::array::from_fn(|index| {
            let src = u32::from(source[index]) * src_factor;
            let dst = u32::from(destination[index]) * dst_factor;
            ((src + dst) >> 8).min(255) as u8
        })
    }
}

struct DrawState<'a> {
    viewport: [f64; 6],
    projection: [f64; 6],
    perspective: bool,
    origin: [i32; 2],
    bounds: [i32; 4],
    cull_mode: u32,
    tev: GxTevProgram,
    tev_registers: &'a GxTevRegisters,
    raster: Option<RasterSource>,
    texture_coordinates: [Option<GxTexCoord>; 2],
    textures: [Option<RasterTexture<'a>>; 2],
    constant_color: Option<[u8; 4]>,
    alpha_test: AlphaTest,
    blend: ColorBlend,
    rgba6: bool,
    dither: bool,
    destination_alpha: Option<u8>,
    write_rgb: bool,
    write_alpha: bool,
    depth_compare: Option<Compare>,
    early_depth: bool,
    write_depth: bool,
}

impl<'a> DrawState<'a> {
    fn from_draw(draw: &GxDraw<'a>) -> Result<Self, &'static str> {
        let GxDraw { bp, xf, target, .. } = draw;
        let pixels = target
            .width
            .checked_mul(target.height)
            .ok_or("invalid GX software target dimensions")?;
        let width = i32::try_from(target.width).map_err(|_| "invalid GX software target width")?;
        let height =
            i32::try_from(target.height).map_err(|_| "invalid GX software target height")?;
        if pixels != target.color.len() || pixels != target.depth24.len() {
            return Err("invalid GX software target planes");
        }
        if xf.len() < 0x1040 {
            return Err("incomplete GX transform state");
        }
        let tev = GxTevProgram::from_bp(bp).map_err(GxTevError::message)?;
        let mut texture_coordinates = [None, None];
        let mut textures = [None, None];
        let mut raster_channel = None;
        for (index, stage) in tev.stages().into_iter().enumerate() {
            let Some(stage) = stage else {
                continue;
            };
            if let Some(channel) = stage.raster_channel() {
                if raster_channel.is_some_and(|previous| previous != channel) {
                    return Err("GX software TEV requires the same raster channel across stages");
                }
                raster_channel = Some(channel);
            }
            if let Some((map, coordinate)) = stage.texture_source() {
                let ram = draw
                    .guest_ram
                    .ok_or("GX software texture requires guest RAM")?;
                if texture_coordinates[coordinate].is_none() {
                    texture_coordinates[coordinate] =
                        Some(GxTexCoord::from_state(bp, xf, coordinate)?);
                }
                textures[index] = Some(RasterTexture {
                    coordinate,
                    image: GxTexture::from_bp_with_tlut(bp, map, ram, draw.tlut)
                        .map_err(GxTextureError::message)?,
                });
            }
        }
        if bp[0] & ((3 << 8) | (1 << 19)) != 0 {
            return Err("GX software flat shading, antialiasing or depth-freeze state");
        }
        if bp[0xf5] & (3 << 2) != 0 || bp[0xf1] >> 21 != 0 {
            return Err("GX software depth texture or fog state");
        }
        let mut raster = None;
        if let Some(channel) = raster_channel {
            let xf_channels = (xf[0x1009] & 3) as usize;
            if xf_channels != ((bp[0] >> 4) & 7) as usize || xf_channels > 2 {
                return Err("GX software BP and XF color channel count mismatch");
            }
            if channel < xf_channels {
                let rgb = xf[0x100e + channel];
                let alpha = xf[0x1010 + channel];
                if (rgb | alpha) & 2 != 0 {
                    return Err("GX software lighting");
                }
                raster = Some(RasterSource {
                    channel,
                    material: xf[0x100c + channel].to_be_bytes(),
                    vertex_rgb: rgb & 1 != 0,
                    vertex_alpha: alpha & 1 != 0,
                });
            }
        }
        let blend = ColorBlend::from_bp(bp[0x41])?;
        let rgba6 = match bp[0x43] & 7 {
            0 => false,
            1 => true,
            _ => return Err("GX software requires RGB8/Z24 or RGBA6/Z24"),
        };
        if bp[0x44] & BOTH_FIELDS != BOTH_FIELDS {
            return Err("GX software field masking");
        }
        if xf[0x1005] & 7 != 0 {
            return Err("GX software disabled clipping");
        }
        let perspective = match xf[0x1026] {
            0 => true,
            1 => false,
            _ => return Err("GX software unrecognized projection"),
        };
        let registers =
            |first| std::array::from_fn(|offset| f64::from(f32::from_bits(xf[first + offset])));
        let viewport: [f64; 6] = registers(0x101a);
        let projection = registers(0x1020);
        if !viewport.into_iter().chain(projection).all(f64::is_finite) {
            return Err("GX software nonfinite viewport or projection");
        }
        let origin = [
            ((bp[0x59] & 0x1ff) * 2) as i32,
            (((bp[0x59] >> 10) & 0x1ff) * 2) as i32,
        ];
        let scissor = |word: u32| {
            [
                ((word >> 12) & 0x7ff) as i32 - origin[0],
                (word & 0x7ff) as i32 - origin[1],
            ]
        };
        let [left, top] = scissor(bp[0x20]);
        let [right, bottom] = scissor(bp[0x21]);
        let depth_compare = (bp[0x40] & 1 != 0).then(|| Compare::from_bits(bp[0x40] >> 1));
        let constant_color = (raster.is_none() && textures.iter().all(Option::is_none))
            .then(|| tev.shade(draw.tev_registers, [0; 4], [[0; 4]; 2]));
        Ok(Self {
            viewport,
            projection,
            perspective,
            origin,
            bounds: [
                left.max(0),
                top.max(0),
                right.min(width - 1),
                bottom.min(height - 1),
            ],
            cull_mode: (bp[0] & CULL_MASK) >> CULL_SHIFT,
            tev,
            tev_registers: draw.tev_registers,
            constant_color,
            raster,
            texture_coordinates,
            textures,
            alpha_test: AlphaTest::from_bp(bp[0xf3]),
            blend,
            rgba6,
            dither: rgba6 && bp[0x41] & 4 != 0,
            destination_alpha: (rgba6 && bp[0x42] & (1 << 8) != 0).then_some(bp[0x42] as u8),
            write_rgb: bp[0x41] & 8 != 0,
            write_alpha: rgba6 && bp[0x41] & 16 != 0,
            depth_compare,
            early_depth: bp[0x43] & EARLY_DEPTH != 0,
            write_depth: depth_compare.is_some() && bp[0x40] & 16 != 0,
        })
    }

    fn transform(&self, vertex: &GxVertex, xf: &[u32]) -> Result<ClipVertex, &'static str> {
        let [x, y, z] = vertex
            .position
            .ok_or("GX software skipped position index")?
            .map(f64::from);
        let first = usize::from(vertex.position_matrix) * 4;
        let matrix = xf
            .get(first..first + 12)
            .filter(|_| first + 12 <= 256)
            .ok_or("GX software position matrix crosses XF position memory")?;
        let vs = [x, y, z, 1.0];
        let transform = |row: usize| {
            matrix[row * 4..row * 4 + 4]
                .iter()
                .zip(vs)
                .map(|(word, v)| f64::from(f32::from_bits(*word)) * v)
                .sum::<f64>()
        };
        let [x, y, z] = [transform(0), transform(1), transform(2)];
        let [a, b, c, d, e, f] = self.projection;
        let (offset, w) = if self.perspective {
            (z, -z)
        } else {
            (1.0, 1.0)
        };
        let [x, y, z] = [a * x + b * offset, c * y + d * offset, e * z + f];
        let position = [x, y, z, w];
        if !position.into_iter().all(f64::is_finite) {
            return Err("GX software nonfinite vertex coordinates");
        }
        let mut color = [0; 4];
        if let Some(source) = &self.raster {
            color = source.material;
            if source.vertex_rgb || source.vertex_alpha {
                let vertex_color =
                    vertex.colors[source.channel].ok_or("GX software missing vertex color")?;
                if source.vertex_rgb {
                    color[..3].copy_from_slice(&vertex_color[..3]);
                }
                if source.vertex_alpha {
                    color[3] = vertex_color[3];
                }
            }
        }
        let mut uv = [[0.0; 2]; 2];
        let attributes = [
            (vertex.texture_coordinate, vertex.texture_matrix),
            (vertex.texture_coordinate_1, vertex.texture_matrix_1),
        ];
        for (slot, layout) in self.texture_coordinates.iter().enumerate() {
            if let Some(layout) = layout {
                let (coordinates, matrix) = attributes[slot];
                uv[slot] = layout.transform(
                    coordinates.ok_or("GX software missing vertex texture coordinate")?,
                    matrix,
                    xf,
                )?;
            }
        }
        Ok(ClipVertex {
            position,
            color: color.map(f64::from),
            uv,
        })
    }

    fn screen_vertex(&self, vertex: ClipVertex) -> ScreenVertex {
        let [x, y, z, w] = vertex.position;
        let reciprocal_w = 1.0 / w;
        let [
            half_width,
            half_height,
            depth_range,
            x_origin,
            y_origin,
            far_depth,
        ] = self.viewport;
        ScreenVertex {
            x: x * reciprocal_w * half_width + x_origin - f64::from(self.origin[0]),
            y: y * reciprocal_w * half_height + y_origin - f64::from(self.origin[1]),
            depth: z * reciprocal_w * depth_range + far_depth,
            reciprocal_w,
            color: vertex.color,
            uv: vertex.uv,
        }
    }

    fn clip_and_rasterize(&self, triangle: [ClipVertex; 3], target: &mut GxRenderTarget<'_>) {
        let [a, b, c] = triangle.map(ClipVertex::outcode);
        if a & b & c != 0 || self.culls_triangle(triangle) {
            return;
        }
        let active_planes = a | b | c;
        if active_planes == 0 && triangle.iter().all(|v| v.position[3] > 0.0) {
            self.rasterize(triangle.map(|v| self.screen_vertex(v)), target);
            return;
        }
        // Each clipping plane adds at most one vertex to a convex polygon.
        let mut input = [triangle[0]; MAX_CLIPPED_VERTICES];
        let mut output = input;
        input[..3].copy_from_slice(&triangle);
        let mut count = 3;
        for (index, plane) in CLIP_PLANES.into_iter().enumerate() {
            if active_planes & (1 << index) != 0 {
                count = clip_polygon(&input[..count], &mut output, plane);
                if count < 3 {
                    return;
                }
                std::mem::swap(&mut input, &mut output);
            }
        }
        let mut screen = input[..count]
            .iter()
            .filter(|vertex| vertex.position[3] > 0.0)
            .map(|vertex| self.screen_vertex(*vertex));
        let (Some(first), Some(mut previous)) = (screen.next(), screen.next()) else {
            return;
        };
        for current in screen {
            self.rasterize([first, previous, current], target);
            previous = current;
        }
    }

    fn culls_triangle(&self, triangle: [ClipVertex; 3]) -> bool {
        match self.cull_mode {
            0 => false,
            3 => true,
            mode => {
                let [[ax, ay, _, aw], [bx, by, _, bw], [cx, cy, _, cw]] =
                    triangle.map(|vertex| vertex.position);
                // The homogeneous winding remains defined before near-plane clipping.
                let winding =
                    ax * (by * cw - cy * bw) - ay * (bx * cw - cx * bw) + aw * (bx * cy - cx * by);
                let clockwise = (winding <= 0.0) ^ (self.viewport[1] > 0.0);
                // Raw BP values 1 and 2 discard opposite windings. A positive
                // XF viewport height swaps which winding each value discards.
                if clockwise {
                    mode == CULL_FRONT
                } else {
                    mode == CULL_BACK
                }
            }
        }
    }

    fn test_depth(&self, depth: u32, stored: &mut u32) -> bool {
        if let Some(compare) = self.depth_compare
            && !compare.test(depth, *stored)
        {
            return false;
        }
        if self.write_depth {
            *stored = depth;
        }
        true
    }

    fn store_color(&self, source: [u8; 4], pixel: &mut [u8; 4], x: usize, y: usize) {
        let mut output = self.blend.rgba(source, *pixel);
        if self.rgba6 {
            if let Some(alpha) = self.destination_alpha {
                output[3] = alpha;
            }
            if self.dither && self.write_rgb {
                let threshold = [[0, 2], [3, 1]][y & 1][x & 1];
                for channel in &mut output[..3] {
                    *channel = *channel - (*channel >> 6) + threshold;
                }
            }
            output = output.map(quantize_rgba6);
        } else {
            output[3] = 255;
        }
        if self.write_rgb {
            pixel[..3].copy_from_slice(&output[..3]);
        }
        if self.write_alpha || !self.rgba6 {
            pixel[3] = output[3];
        }
    }

    fn rasterize(&self, mut vertices: [ScreenVertex; 3], target: &mut GxRenderTarget<'_>) {
        let mut area = edge(vertices[0], vertices[1], vertices[2].x, vertices[2].y);
        if area == 0.0 {
            return;
        }
        if area < 0.0 {
            vertices.swap(1, 2);
            area = -area;
        }
        let [left, top, right, bottom] = self.bounds;
        let [a, b, c] = vertices;
        let x_min = left.max((a.x.min(b.x).min(c.x) - 0.5).ceil() as i32);
        let x_max = right.min((a.x.max(b.x).max(c.x) - 0.5).floor() as i32);
        let y_min = top.max((a.y.min(b.y).min(c.y) - 0.5).ceil() as i32);
        let y_max = bottom.min((a.y.max(b.y).max(c.y) - 0.5).floor() as i32);
        let edges = [(b, c), (c, a), (a, b)];
        let top_left = edges.map(|(first, second)| {
            let dy = second.y - first.y;
            dy < 0.0 || (dy == 0.0 && second.x > first.x)
        });
        for y in y_min..=y_max {
            for x in x_min..=x_max {
                let samples = edges.map(|(first, second)| {
                    edge(first, second, f64::from(x) + 0.5, f64::from(y) + 0.5)
                });
                if samples
                    .into_iter()
                    .zip(top_left)
                    .any(|(e, inclusive)| e < 0.0 || (e == 0.0 && !inclusive))
                {
                    continue;
                }
                let idx = y as usize * target.width + x as usize;
                let weights = samples.map(|sample| sample / area);
                let depth = weights
                    .into_iter()
                    .zip(vertices)
                    .map(|(weight, vertex)| weight * vertex.depth)
                    .sum::<f64>()
                    .clamp(0.0, f64::from(MAX_DEPTH)) as u32;
                // With Z compare before texturing, an alpha reject cannot
                // undo a depth update. With late Z, alpha must pass first.
                if self.early_depth && !self.test_depth(depth, &mut target.depth24[idx]) {
                    continue;
                }
                let source = self.constant_color.unwrap_or_else(|| {
                    let perspective_weights =
                        std::array::from_fn(|i| weights[i] * vertices[i].reciprocal_w);
                    let divisor = perspective_weights.iter().sum::<f64>();
                    let color = if self.raster.is_some() {
                        std::array::from_fn(|channel| {
                            interpolate_color(vertices, perspective_weights, divisor, channel)
                        })
                    } else {
                        // This draw has no resolved XF color source. Every raster channel is zero.
                        [0; 4]
                    };
                    let texels = self.textures.each_ref().map(|stage| {
                        stage.as_ref().map_or([0; 4], |texture| {
                            let [s, t] = std::array::from_fn(|axis| {
                                let coord = vertices
                                    .iter()
                                    .zip(perspective_weights)
                                    .map(|(vertex, weight)| {
                                        vertex.uv[texture.coordinate][axis] * weight
                                    })
                                    .sum::<f64>()
                                    / divisor;
                                (coord * 128.0) as i32
                            });
                            texture.image.sample(s, t)
                        })
                    });
                    self.tev.shade(self.tev_registers, color, texels)
                });
                if !self.alpha_test.passes(source[3])
                    || (!self.early_depth && !self.test_depth(depth, &mut target.depth24[idx]))
                {
                    continue;
                }
                if self.write_rgb || self.write_alpha {
                    self.store_color(source, &mut target.color[idx], x as usize, y as usize);
                }
            }
        }
    }
}

fn interpolate_color(
    vertices: [ScreenVertex; 3],
    weights: [f64; 3],
    divisor: f64,
    channel: usize,
) -> u8 {
    (vertices
        .into_iter()
        .zip(weights)
        .map(|(vertex, weight)| vertex.color[channel] * weight)
        .sum::<f64>()
        / divisor)
        .round() as u8
}

fn clip_polygon(
    input: &[ClipVertex],
    output: &mut [ClipVertex; MAX_CLIPPED_VERTICES],
    plane: [f64; 4],
) -> usize {
    let mut previous = input[input.len() - 1];
    let mut previous_distance = previous.plane_distance(plane);
    let mut count = 0;
    for &current in input {
        let distance = current.plane_distance(plane);
        if (previous_distance < 0.0 && distance > 0.0)
            || (previous_distance > 0.0 && distance < 0.0)
        {
            output[count] = previous.intersection(current, previous_distance, distance);
            count += 1;
        }
        if distance >= 0.0 {
            output[count] = current;
            count += 1;
        }
        previous = current;
        previous_distance = distance;
    }
    count
}

fn edge(first: ScreenVertex, second: ScreenVertex, x: f64, y: f64) -> f64 {
    (second.x - first.x) * (y - first.y) - (second.y - first.y) * (x - first.x)
}

impl GxDrawSink for GxSoftwareRenderer {
    fn draw(&mut self, mut draw: GxDraw<'_>) -> Result<(), &'static str> {
        let independent_triangles = match draw.topology {
            GxTopology::Triangles if draw.vertices.len().is_multiple_of(3) => true,
            GxTopology::Triangles => {
                return Err("GX software requires complete independent triangles");
            }
            GxTopology::Quads | GxTopology::TriangleStrip | GxTopology::TriangleFan => false,
            _ => return Err("GX software supports only triangles, strips, fans, and quads"),
        };
        // Compact suppressed indexed positions before assembling strips, fans,
        // or quads so they do not consume a center vertex or a winding step.
        let vertices = draw
            .vertices
            .iter()
            .filter(|vertex| independent_triangles || vertex.position.is_some());
        let mut count = if independent_triangles {
            draw.vertices.len()
        } else {
            vertices.clone().count()
        };
        if draw.topology == GxTopology::Quads && count % 4 != 3 {
            count -= count % 4;
        }
        if count < 3 {
            count = 0;
        }
        let state = DrawState::from_draw(&draw)?;
        self.vertices.clear();
        self.vertices
            .try_reserve(count)
            .map_err(|_| "GX software transform buffer allocation")?;
        for vertex in vertices.take(count) {
            self.vertices.push(state.transform(vertex, draw.xf)?);
        }

        let mut rasterize = |triangle| state.clip_and_rasterize(triangle, &mut draw.target);
        match draw.topology {
            GxTopology::Quads => {
                // GX uses the 0–2 diagonal and draws a final group of three as a triangle.
                let (complete, remainder) = self.vertices.as_chunks::<4>();
                for &[a, b, c, d] in complete {
                    rasterize([a, b, c]);
                    rasterize([a, c, d]);
                }
                if let &[a, b, c] = remainder {
                    rasterize([a, b, c]);
                }
            }
            GxTopology::Triangles => {
                for &triangle in self.vertices.as_chunks::<3>().0 {
                    rasterize(triangle);
                }
            }
            GxTopology::TriangleStrip => {
                for (index, window) in self.vertices.windows(3).enumerate() {
                    let [a, b, c] = [window[0], window[1], window[2]];
                    rasterize(if index % 2 == 0 { [a, b, c] } else { [a, c, b] });
                }
            }
            GxTopology::TriangleFan => {
                if let Some((&center, rim)) = self.vertices.split_first() {
                    for edge in rim.windows(2) {
                        rasterize([center, edge[0], edge[1]]);
                    }
                }
            }
            _ => unreachable!("unsupported GX primitive validated before transforming"),
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::memory::WiiRam;

    // An add stage with A, B, C zero and D set to raster RGB and alpha.
    const TEV_RASTER_RGB: u32 = (1 << 19) | 0xfffa;
    const TEV_RASTER_ALPHA: u32 = (1 << 19) | 0xffd0;

    const TEXTURED_WIDTH: usize = 320;
    const TEXTURED_HEIGHT: usize = 264;

    struct TexturedFixture {
        bp: [u32; 256],
        xf: Vec<u32>,
        ram: WiiRam,
        registers: GxTevRegisters,
        vertices: [GxVertex; 3],
    }

    impl TexturedFixture {
        fn new() -> Self {
            let (mut bp, mut xf) = state();
            bp[0] = 1; // TEX0, no XF raster channel.
            bp[0x20] = (342 << 12) | 342;
            bp[0x21] =
                ((342 + TEXTURED_WIDTH as u32 - 1) << 12) | (342 + TEXTURED_HEIGHT as u32 - 1);
            bp[0x28] = 1 << 6;
            bp[0x30] = 3;
            bp[0x31] = 3;
            bp[0x40] = 1 | (7 << 1) | (1 << 4); // Always update depth.
            bp[0x88] = (6 << 20) | (3 << 10) | 3;
            let address = 0x2000;
            bp[0x94] = address >> 5;
            bp[0xc0] = (1 << 19) | 0xfff8; // D = TEXC.
            bp[0xc1] = (1 << 19) | 0xffc0; // D = TEXA.

            xf.resize(0x1058, 0);
            xf[0x1009] = 0;
            xf[0x101a..0x1020]
                .copy_from_slice(&[160.0_f32, -132.0, 8.0, 502.0, 474.0, 8.0].map(f32::to_bits));
            xf[0x103f] = 1;
            xf[0x1040] = 5 << 7;
            xf[..12].copy_from_slice(
                &[
                    1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
                ]
                .map(f32::to_bits),
            );
            xf[12..20]
                .copy_from_slice(&[1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0].map(f32::to_bits));

            let mut ram = WiiRam::default();
            let texture = ram.dma_bytes(address, 64).unwrap();
            for i in 0..16 {
                texture[2 * i] = 128 + i as u8;
                texture[2 * i + 1] = 17 + 13 * i as u8;
                texture[32 + 2 * i] = 5 + 9 * i as u8;
                texture[33 + 2 * i] = 37 + 3 * i as u8;
            }
            let mut vertices = triangle();
            for (vertex, (position, uv)) in vertices.iter_mut().zip([
                ([-1.0, 1.0, -0.5], [0.0, 0.0]),
                ([1.0, 1.0, -0.5], [1.0, 0.0]),
                ([-1.0, -1.0, -0.5], [0.0, 1.0]),
            ]) {
                vertex.position = Some(position);
                vertex.position_matrix = 0;
                vertex.texture_coordinate = Some(uv);
                vertex.texture_matrix = 3;
            }
            Self {
                bp,
                xf,
                ram,
                registers: GxTevRegisters::default(),
                vertices,
            }
        }

        fn render(
            &self,
            renderer: &mut GxSoftwareRenderer,
            color: &mut [[u8; 4]],
            depth24: &mut [u32],
        ) {
            renderer
                .draw(GxDraw {
                    topology: GxTopology::Triangles,
                    vertices: &self.vertices,
                    bp: &self.bp,
                    tev_registers: &self.registers,
                    xf: &self.xf,
                    guest_ram: Some(&self.ram),
                    tlut: None,
                    target: GxRenderTarget {
                        width: TEXTURED_WIDTH,
                        height: TEXTURED_HEIGHT,
                        color,
                        depth24,
                    },
                })
                .unwrap();
        }
    }

    fn texture_only_signature(color: &[[u8; 4]], depth: &[u32]) -> u64 {
        color.iter().zip(depth).fold(0u64, |hash, (&rgba, &z)| {
            hash.wrapping_mul(0x100000001b3)
                ^ (u64::from(u32::from_be_bytes(rgba)) << 32 | u64::from(z))
        })
    }

    #[test]
    fn renders_texture_only_tev_without_raster_color() {
        let fixture = TexturedFixture::new();
        let mut color = vec![[0; 4]; TEXTURED_WIDTH * TEXTURED_HEIGHT];
        let mut depth = vec![MAX_DEPTH; color.len()];
        fixture.render(&mut GxSoftwareRenderer::default(), &mut color, &mut depth);
        assert_eq!(
            texture_only_signature(&color, &depth),
            0x46b0_8435_6298_6965
        );
    }

    #[test]
    fn samples_the_selected_texcoord_after_clipping_and_perspective_correction() {
        let mut fixture = TexturedFixture::new();
        fixture.bp[0] = 2;
        fixture.bp[0x28] = (1 << 6) | (1 << 3) | 1; // TEX1 coordinate and map 1.
        fixture.bp[0x32] = 7; // TEX1 normalizes S using 8 instead of TEX0's 4.
        fixture.bp[0x33] = 3;
        fixture.xf[0x1024] = 0.0_f32.to_bits();
        fixture.xf[0x1025] = (-0.5_f32).to_bits();
        fixture.xf[0x1026] = 0; // Perspective W is -Z.
        fixture.xf[0x103f] = 2;
        fixture.xf[0x1041] = 6 << 7;
        fixture.xf[0x1012] = 1;
        fixture.xf[0x1051] = 3;
        fixture.xf[24..32]
            .copy_from_slice(&[0.5_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0].map(f32::to_bits));
        fixture.xf[0x500..0x50c].copy_from_slice(
            &[
                1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            ]
            .map(f32::to_bits),
        );
        fixture.xf.copy_within(0x500..0x50c, 0x50c);
        fixture.xf[0x50f] = 0.25_f32.to_bits(); // TEX1 post matrix shifts S.
        fixture.bp[0x89] = (3 << 10) | 7; // An 8x4 I4 image in one 8x8 tile.
        let address = 0x2040;
        fixture.bp[0x95] = address >> 5;
        let image = fixture.ram.dma_bytes(address, 32).unwrap();
        for (row, texels) in image.chunks_exact_mut(4).enumerate() {
            for (pair, packed) in texels.iter_mut().enumerate() {
                let intensity = ((row * 4 + pair * 2) & 15) as u8;
                *packed = intensity << 4 | (intensity + 1);
            }
        }
        for (vertex, (position, uv)) in fixture.vertices.iter_mut().zip([
            ([-2.0, 1.0, -1.0], [0.0, 0.0]),
            ([2.0, 2.0, -2.0], [1.0, 0.0]),
            ([-1.0, -1.0, -1.0], [0.0, 1.0]),
        ]) {
            vertex.position = Some(position);
            vertex.texture_coordinate = Some([1.0, 0.0]);
            vertex.texture_coordinate_1 = Some(uv);
            vertex.texture_matrix_1 = 6;
        }

        let mut renderer = GxSoftwareRenderer::default();
        let mut color = vec![[0; 4]; TEXTURED_WIDTH * TEXTURED_HEIGHT];
        let mut depth = vec![MAX_DEPTH; color.len()];
        fixture.render(&mut renderer, &mut color, &mut depth);
        let pixel = 80 * TEXTURED_WIDTH + 130;
        // The first vertex clips at the left edge. With perspective correction
        // this pixel reads I4 texel (3, 1), whereas affine ST reaches (4, 1).
        assert_eq!(color[pixel], [119, 119, 119, 255]);
        assert_ne!(depth[pixel], MAX_DEPTH);

        // Keep map 1 and select the separate TEX0 coordinate and matrix.
        fixture.bp[0x28] &= !(1 << 3);
        fixture.render(&mut renderer, &mut color, &mut depth);
        assert_eq!(color[pixel], [68, 68, 68, 255]);
    }

    #[test]
    fn draws_the_pal_boot_quad_recipe_with_i4_mask_and_rgba8_color() {
        let (mut bp, mut xf) = state();
        bp[0] = (1 << 10) | (1 << 4) | 2; // Two TEV stages, one color, two texgens.
        bp[0x20] = (342 << 12) | 342;
        bp[0x28] = 0x40 | (0x49 << 12); // Routes (map/coord) 0/0 and 1/1.
        bp[0x30..0x34].copy_from_slice(&[7, 3, 3, 3]);
        bp[0x41] = 8 | 1 | (4 << 8) | (5 << 5); // SrcAlpha/InvSrcAlpha.
        bp[0x80] = (1 << 4) | (1 << 7); // Linear I4 mask.
        bp[0x88] = (3 << 10) | 7;
        bp[0x89] = (6 << 20) | (3 << 10) | 3; // Nearest RGBA8.
        bp[0x94] = 0x2000 >> 5;
        bp[0x95] = 0x2040 >> 5;
        bp[0xc0] = (1 << 19) | 0xffff; // Zero RGB -> PREV.
        bp[0xc1] = (1 << 19) | 0xf280; // TEXA * RASA -> APREV.
        bp[0xc2] = (1 << 19) | 0xf8af; // TEXC * RASC -> PREV.
        bp[0xc3] = (1 << 19) | 0xff80; // D = APREV.

        xf.resize(0x1058, 0);
        xf[0x1010] = 1; // Source the unlit alpha channel from the vertex.
        xf[0x103f..0x1042].copy_from_slice(&[2, 5 << 7, 6 << 7]);
        xf[..12].copy_from_slice(
            &[
                1.0_f32, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            ]
            .map(f32::to_bits),
        );
        let mut ram = WiiRam::default();
        for line in ram.dma_bytes(0x2000, 32).unwrap().chunks_exact_mut(4) {
            line.copy_from_slice(&[0, 0, 0x88, 0x88]);
        }
        let image = ram.dma_bytes(0x2040, 64).unwrap();
        for texel in 0..16 {
            image[2 * texel..2 * texel + 2].copy_from_slice(&[17, 64 + (texel % 4) as u8 * 32]);
            image[32 + 2 * texel..34 + 2 * texel]
                .copy_from_slice(&[32 + (texel / 4) as u8 * 20, 128]);
        }
        let vertices = [
            ([-1.0, 1.0, -0.5], [0.0, 0.0]),
            ([1.0, 1.0, -0.5], [1.0, 0.0]),
            ([1.0, -1.0, -0.5], [1.0, 1.0]),
            ([-1.0, -1.0, -0.5], [0.0, 1.0]),
        ]
        .map(|(position, uv)| GxVertex {
            position: Some(position),
            position_matrix: 0,
            normal: None,
            colors: [Some([128, 255, 64, 255]), None],
            texture_coordinate: Some(uv),
            texture_matrix: 0,
            texture_coordinate_1: Some([0.75, uv[1]]),
            texture_matrix_1: 0,
        });
        let background = [12, 20, 28, 255];
        let mut color = [background; 64];
        let mut depth = [MAX_DEPTH; 64];
        GxSoftwareRenderer::default()
            .draw(GxDraw {
                topology: GxTopology::Quads,
                vertices: &vertices,
                bp: &bp,
                tev_registers: &GxTevRegisters::default(),
                xf: &xf,
                guest_ram: Some(&ram),
                tlut: None,
                target: GxRenderTarget {
                    width: 8,
                    height: 8,
                    color: &mut color,
                    depth24: &mut depth,
                },
            })
            .unwrap();

        assert_eq!(color[3 * 8 + 1], background);
        // Second map texel (3, 1) times the unlit vertex RGB, blended with 136
        // alpha from the first map. Alpha 17 from the second map is ignored.
        assert_eq!(color[3 * 8 + 6], [48, 37, 30, 255]);
    }

    #[test]
    #[ignore = "device-free benchmark; run with cargo test --release bench_texture_only_draw -- --ignored --nocapture"]
    fn bench_texture_only_draw() {
        use std::{hint::black_box, time::Instant};

        let fixture = TexturedFixture::new();
        let mut renderer = GxSoftwareRenderer::default();
        let mut color = vec![[0; 4]; TEXTURED_WIDTH * TEXTURED_HEIGHT];
        let mut depth = vec![MAX_DEPTH; color.len()];
        fixture.render(&mut renderer, &mut color, &mut depth);
        let mut samples = [0.0; 7];
        for sample in &mut samples {
            let start = Instant::now();
            for _ in 0..24 {
                fixture.render(&mut renderer, black_box(&mut color), black_box(&mut depth));
            }
            *sample = start.elapsed().as_secs_f64() * 1000.0 / 24.0;
        }
        samples.sort_by(f64::total_cmp);
        assert_eq!(color[0], [17, 5, 37, 255]);
        assert_eq!(depth[0], 4);
        assert_eq!(
            texture_only_signature(&color, &depth),
            0x46b0_8435_6298_6965
        );
        println!("texture-only 320x264 draw: {:.3} ms median", samples[3]);
    }

    fn state() -> ([u32; 256], Vec<u32>) {
        let mut bp = [0; 256];
        bp[0] = 1 << 4;
        bp[0x20] = (344 << 12) | 342;
        bp[0x21] = (349 << 12) | 349;
        bp[0x40] = 1 | (1 << 1) | (1 << 4);
        bp[0x41] = 8;
        bp[0x44] = 3;
        bp[0x59] = (171 << 10) | 171;
        bp[0xc0] = TEV_RASTER_RGB;
        bp[0xc1] = TEV_RASTER_ALPHA;
        bp[0xf3] = 0x3f0000;
        bp[0xf6] = 4;
        bp[0xf7] = 14;
        let mut xf = vec![0; 0x1040];
        xf[0x1009] = 1;
        xf[0x100e] = 1;
        xf[0x101a..0x1020]
            .copy_from_slice(&[4.0_f32, -4.0, 8.0, 346.0, 346.0, 8.0].map(f32::to_bits));
        xf[0x1020..0x1026].copy_from_slice(&[1.0_f32, 0.0, 1.0, 0.0, 1.0, 0.0].map(f32::to_bits));
        xf[0x1026] = 1;
        xf[12..24].copy_from_slice(
            &[
                1.0_f32, 0.0, 0.0, 0.5, 0.0, 1.0, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0,
            ]
            .map(f32::to_bits),
        );
        (bp, xf)
    }

    fn triangle() -> [GxVertex; 3] {
        [
            ([-1.0, 0.5, -0.5], [255, 0, 0, 255]),
            ([0.0, 0.5, -0.5], [0, 255, 0, 255]),
            ([-1.0, -0.5, -0.5], [0, 0, 255, 255]),
        ]
        .map(|(position, color)| GxVertex {
            position: Some(position),
            position_matrix: 3,
            normal: None,
            colors: [Some(color), None],
            texture_coordinate: None,
            texture_matrix: 0,
            texture_coordinate_1: None,
            texture_matrix_1: 0,
        })
    }

    #[test]
    fn draws_an_xf_transformed_triangle_with_scissor_and_depth_testing() {
        let (mut bp, xf) = state();
        bp[0x20] = (345 << 12) | 342;
        let vertices = triangle();
        let mut color = [[0; 4]; 64];
        let mut depth = [MAX_DEPTH; 64];
        depth[2 * 8 + 4] = 2;
        GxSoftwareRenderer::default()
            .draw(GxDraw {
                topology: GxTopology::Triangles,
                vertices: &vertices,
                bp: &bp,
                tev_registers: &GxTevRegisters::default(),
                xf: &xf,
                guest_ram: None,
                tlut: None,
                target: GxRenderTarget {
                    width: 8,
                    height: 8,
                    color: &mut color,
                    depth24: &mut depth,
                },
            })
            .unwrap();
        assert_eq!(color[2 * 8 + 3], [128, 96, 32, 255]);
        assert_eq!(depth[2 * 8 + 3], 4);
        assert_eq!(color[2 * 8 + 2], [0; 4], "left scissor");
        assert_eq!(depth[2 * 8 + 2], MAX_DEPTH);
        assert_eq!(color[2 * 8 + 4], [0; 4], "nearer stored depth");
        assert_eq!(depth[2 * 8 + 4], 2);
        assert_eq!(color[4 * 8 + 4], [0; 4], "outside triangle");
    }

    #[test]
    fn draws_quads_in_gx_winding_and_consumes_partial_groups() {
        let (mut bp, mut xf) = state();
        bp[0] |= CULL_BACK << CULL_SHIFT;
        bp[0x40] = 1 | (7 << 1) | 16; // Always write depth so overlap is visible in blending.
        bp[0x41] = 8 | 1 | (4 << 8) | (5 << 5);
        xf[0x1010] = 1;
        let [mut a, mut b, mut d] = triangle();
        let mut c = d;
        c.position = Some([0.0, -0.5, -0.5]);
        for (vertex, color) in [&mut a, &mut b, &mut c, &mut d].into_iter().zip([
            [255, 0, 0, 128],
            [0, 255, 0, 128],
            [0, 0, 255, 128],
            [255, 255, 255, 128],
        ]) {
            vertex.colors = [Some(color), None];
        }

        let mut renderer = GxSoftwareRenderer::default();
        let registers = GxTevRegisters::default();
        let mut render = |topology, vertices: &[GxVertex]| {
            let mut color = [[0; 4]; 64];
            let mut depth = [MAX_DEPTH; 64];
            renderer
                .draw(GxDraw {
                    topology,
                    vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();
            (color, depth)
        };
        let expected = render(GxTopology::Triangles, &[a, b, c, a, c, d]);
        assert_eq!(render(GxTopology::Quads, &[a, b, c, d]), expected);
        let (color, depth) = expected;
        // The 0–2 diagonal crosses pixel centers here. Each gets one blend, with no seam.
        assert_eq!(color[2 * 8 + 2], [112, 0, 16, 255]);
        for y in 0..8 {
            for x in 0..8 {
                let covered = (2..6).contains(&x) && (2..6).contains(&y);
                assert_eq!(depth[y * 8 + x], if covered { 4 } else { MAX_DEPTH });
            }
        }

        let skipped = GxVertex {
            position: None,
            ..a
        };
        let extra = GxVertex {
            position: Some([f32::NAN, 0.0, 0.0]),
            ..a
        };
        assert_eq!(render(GxTopology::Quads, &[a, skipped, b, c, d]), expected);
        assert_eq!(render(GxTopology::Quads, &[a, b, c, d, extra]), expected);
        assert_eq!(
            render(GxTopology::Quads, &[a, b, c, d, extra, extra]),
            expected
        );
        assert_eq!(
            render(GxTopology::Quads, &[extra, extra]),
            ([[0; 4]; 64], [MAX_DEPTH; 64])
        );
        assert_eq!(
            render(GxTopology::Quads, &[a, b, c]),
            render(GxTopology::Triangles, &[a, b, c])
        );
        assert_eq!(
            render(GxTopology::Quads, &[a, b, c, d, a, b, c]),
            render(GxTopology::Triangles, &[a, b, c, a, c, d, a, b, c])
        );
    }

    #[test]
    fn draws_strips_and_fans_in_gx_order_after_skipping_indexed_positions() {
        let (mut bp, mut xf) = state();
        bp[0] |= CULL_BACK << CULL_SHIFT;
        bp[0x40] = 1 | (7 << 1) | 16;
        bp[0x41] = 8 | 1 | (4 << 8) | (5 << 5);
        xf[0x1010] = 1;
        let [mut a, mut b, mut d] = triangle();
        let mut c = d;
        c.position = Some([0.0, -0.5, -0.5]);
        let mut e = d;
        e.position = Some([-0.5, -1.0, -0.5]);
        for (vertex, color) in [&mut a, &mut b, &mut c, &mut d, &mut e].into_iter().zip([
            [255, 0, 0, 128],
            [0, 255, 0, 128],
            [0, 0, 255, 128],
            [255, 255, 255, 128],
            [255, 128, 0, 128],
        ]) {
            vertex.colors = [Some(color), None];
        }
        let skipped = GxVertex {
            position: None,
            ..a
        };
        let extra = GxVertex {
            position: Some([f32::NAN, 0.0, 0.0]),
            ..a
        };
        let mut renderer = GxSoftwareRenderer::default();
        let registers = GxTevRegisters::default();
        let mut render = |topology, vertices: &[GxVertex]| {
            let mut color = [[0; 4]; 64];
            let mut depth = [MAX_DEPTH; 64];
            renderer
                .draw(GxDraw {
                    topology,
                    vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();
            (color, depth)
        };

        let strip = render(GxTopology::Triangles, &[a, b, d, b, c, d, d, c, e]);
        assert_eq!(strip.1[4 * 8 + 4], 4, "odd triangle survived backface cull");
        assert_eq!(
            strip.1[6 * 8 + 3],
            4,
            "third triangle survived backface cull"
        );
        assert_eq!(
            render(
                GxTopology::TriangleStrip,
                &[skipped, a, b, skipped, d, c, e]
            ),
            strip
        );
        // A submitted duplicate vertex creates a degenerate triangle and
        // still advances winding, unlike a skipped position index.
        assert_eq!(
            render(GxTopology::TriangleStrip, &[a, b, d, d, c, e]),
            render(GxTopology::Triangles, &[a, b, d, b, d, d, d, d, c, d, e, c])
        );

        let fan = render(GxTopology::Triangles, &[a, b, c, a, c, e, a, e, d]);
        assert_eq!(fan.1[5 * 8 + 2], 4, "fan covers the final wedge");
        assert_eq!(
            render(GxTopology::TriangleFan, &[skipped, a, b, c, skipped, e, d]),
            fan
        );
        for topology in [GxTopology::TriangleStrip, GxTopology::TriangleFan] {
            assert_eq!(
                render(topology, &[extra, skipped, extra]),
                ([[0; 4]; 64], [MAX_DEPTH; 64])
            );
        }
    }

    #[test]
    fn decodes_all_compare_modes_and_alpha_logic_operations() {
        let compares = [
            [false, false, false],
            [true, false, false],
            [false, true, false],
            [true, true, false],
            [false, false, true],
            [true, false, true],
            [false, true, true],
            [true, true, true],
        ];
        for (mode, expected) in compares.into_iter().enumerate() {
            let test = AlphaTest::from_bp(100 | ((mode as u32) << 16) | (7 << 19));
            assert_eq!([99, 100, 101].map(|alpha| test.passes(alpha)), expected);
        }

        let logic = [
            [false, false, true],
            [false, true, true],
            [false, true, false],
            [true, false, true],
        ];
        for (mode, expected) in logic.into_iter().enumerate() {
            let test = AlphaTest::from_bp(
                100 | (200 << 8) | (6 << 16) | (6 << 19) | ((mode as u32) << 22),
            );
            assert_eq!([99, 100, 200].map(|alpha| test.passes(alpha)), expected);
        }
    }

    #[test]
    fn paired_alpha_tests_preserve_early_depth_but_discard_late_depth() {
        let (mut bp, mut xf) = state();
        bp[0xf3] = 64 | (128 << 8) | (6 << 16) | (6 << 19); // Two GreaterEqual with AND.
        xf[0x1010] = 1; // Select vertex alpha instead of material alpha.
        let mut vertices = triangle();
        vertices[0].colors[0].as_mut().unwrap()[3] = 0;
        let mut renderer = GxSoftwareRenderer::default();
        let registers = GxTevRegisters::default();
        let write_z = bp[0x40];
        for (early, depth_enabled) in [(true, true), (false, true), (true, false)] {
            bp[0x43] = if early { EARLY_DEPTH } else { 0 };
            bp[0x40] = if depth_enabled { write_z } else { write_z & !1 };
            let mut color = [[0; 4]; 64];
            let mut depth = [MAX_DEPTH; 64];
            depth[2 * 8 + 4] = 2;
            renderer
                .draw(GxDraw {
                    topology: GxTopology::Triangles,
                    vertices: &vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();

            assert_eq!(
                color[2 * 8 + 2],
                [0; 4],
                "alpha 64 fails the second predicate"
            );
            assert_eq!(
                depth[2 * 8 + 2],
                if early && depth_enabled { 4 } else { MAX_DEPTH }
            );
            assert_eq!(
                color[2 * 8 + 3],
                [128, 96, 32, 255],
                "alpha 128 passes at the reference"
            );
            assert_eq!(depth[2 * 8 + 3], if depth_enabled { 4 } else { MAX_DEPTH });
            assert_eq!(depth[2 * 8 + 4], 2);
            if depth_enabled {
                assert_eq!(
                    color[2 * 8 + 4],
                    [0; 4],
                    "occluded even though its alpha passes"
                );
            }
        }
    }

    #[test]
    fn source_alpha_blending_uses_gx_coefficients_and_truncation() {
        let destination = [0, 255, 20, 255];
        let samples = [
            (0, [0, 255, 20, 255]),
            (127, [126, 128, 16, 191]),
            (128, [128, 126, 16, 191]),
            (255, [255, 0, 13, 255]),
        ];
        for (alpha, expected) in samples {
            assert_eq!(
                ColorBlend::SourceAlpha.rgba([255, 0, 13, alpha], destination),
                expected
            );
        }
        assert!(ColorBlend::from_bp(1 | (6 << 8) | (7 << 5)).is_err());
    }

    #[test]
    fn additive_source_alpha_blending_preserves_destination_at_zero_and_saturates() {
        let destination = [20, 213, 15, 64];
        let blend = ColorBlend::from_bp(1 | (4 << 8) | (1 << 5)).unwrap();
        for (alpha, expected) in [
            (0, destination),
            (127, [146, 255, 15, 127]),
            (128, [148, 255, 15, 128]),
            (255, [255, 255, 16, 255]),
        ] {
            assert_eq!(blend.rgba([255, 128, 1, alpha], destination), expected);
        }
    }

    #[test]
    fn blends_tev_rgb_and_honors_the_color_write_mask() {
        let (mut bp, mut xf) = state();
        xf[0x100c] = 128; // Material alpha, with vertex RGB.
        let vertices = triangle();
        let mut renderer = GxSoftwareRenderer::default();
        let registers = GxTevRegisters::default();
        let destination = [20, 80, 200, 201];
        let source_alpha_factors = (4 << 8) | (5 << 5);
        for (mode, expected) in [
            (8, [191, 32, 32, 255]), // RGB overwrite, blend disabled.
            (8 | 1, [106, 55, 115, 255]),
            (16 | 1, destination), // On RGB8/Z24, alpha-only writes do nothing.
        ] {
            bp[0x41] = mode | source_alpha_factors;
            let mut color = [destination; 64];
            let mut depth = [MAX_DEPTH; 64];
            renderer
                .draw(GxDraw {
                    topology: GxTopology::Triangles,
                    vertices: &vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();
            assert_eq!(color[2 * 8 + 2], expected);
            assert_eq!(depth[2 * 8 + 2], 4);
            assert_eq!(color[4 * 8 + 4], destination);
        }
    }

    #[test]
    fn blends_and_quantizes_untextured_tev_output_with_independent_rgba6_write_masks() {
        let (mut bp, xf) = state();
        bp[0] = 0;
        bp[0x43] = 1;
        bp[0xc0] = (1 << 19) | 0x5fff; // A=C1 alpha, B=C=D=0.
        bp[0xc1] = (1 << 19) | 0xff90; // A=B=C=0, D=C0 alpha.
        let mut registers = GxTevRegisters::default();
        registers.write_bp(0xe2, 128 << 12);
        registers.write_bp(0xe4, 128 << 12);
        let mut renderer = GxSoftwareRenderer::default();
        let vertices = triangle();
        let destination = [20, 81, 203, 0];
        let source_alpha = 1 | (4 << 8) | (5 << 5);
        let additive_alpha = 1 | (4 << 8) | (1 << 5);
        for (mode, expected) in [
            (source_alpha, destination),
            (source_alpha | 8, [73, 105, 166, 0]),
            (source_alpha | 16, [20, 81, 203, 65]),
            (source_alpha | 24, [73, 105, 166, 65]),
            (additive_alpha | 8, [85, 146, 255, 0]),
            (additive_alpha | 16, [20, 81, 203, 65]),
            (additive_alpha | 24, [85, 146, 255, 65]),
        ] {
            bp[0x41] = mode;
            let mut color = [destination; 64];
            let mut depth = [MAX_DEPTH; 64];
            renderer
                .draw(GxDraw {
                    topology: GxTopology::Triangles,
                    vertices: &vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();
            assert_eq!(color[2 * 8 + 2], expected);
            assert_eq!(depth[2 * 8 + 2], 4);
        }
    }

    #[test]
    fn dithers_only_rgba6_rgb_and_leaves_alpha_quantization_uniform() {
        let (mut bp, mut xf) = state();
        bp[0x43] = 1;
        bp[0x41] = 4 | 8 | 16;
        xf[0x100e] = 0;
        xf[0x100c] = 0x6363_6363;
        let mut color = [[0; 4]; 64];
        let mut depth = [MAX_DEPTH; 64];
        GxSoftwareRenderer::default()
            .draw(GxDraw {
                topology: GxTopology::Triangles,
                vertices: &triangle(),
                bp: &bp,
                tev_registers: &GxTevRegisters::default(),
                xf: &xf,
                guest_ram: None,
                tlut: None,
                target: GxRenderTarget {
                    width: 8,
                    height: 8,
                    color: &mut color,
                    depth24: &mut depth,
                },
            })
            .unwrap();
        assert_eq!(color[2 * 8 + 2], [97; 4]);
        assert_eq!(color[2 * 8 + 3], [101, 101, 101, 97]);
        assert_eq!(color[3 * 8 + 2], [101, 101, 101, 97]);
        assert_eq!(color[3 * 8 + 3], [97; 4]);
    }

    #[test]
    fn destination_alpha_overrides_only_the_masked_rgba6_store_after_the_alpha_test() {
        let (mut bp, mut xf) = state();
        xf[0x100e] = 0;
        xf[0x100c] = 0x8080_8080;
        let vertices = triangle();
        let registers = GxTevRegisters::default();
        let mut renderer = GxSoftwareRenderer::default();
        let destination = [20, 81, 203, 0];
        for (format, mask, alpha, threshold, expected) in [
            (1, 24, 63, 128, [73, 105, 166, 60]),
            (1, 8, 63, 128, [73, 105, 166, 0]),
            (1, 16, 63, 128, [20, 81, 203, 60]),
            (1, 24, 200, 129, destination),
            (0, 24, 63, 128, [74, 104, 165, 255]),
        ] {
            bp[0x43] = format;
            bp[0x41] = 1 | (4 << 8) | (5 << 5) | mask;
            bp[0x42] = (1 << 8) | alpha;
            bp[0xf3] = threshold | (threshold << 8) | (6 << 16) | (6 << 19);
            let mut color = [destination; 64];
            let mut depth = [MAX_DEPTH; 64];
            renderer
                .draw(GxDraw {
                    topology: GxTopology::Triangles,
                    vertices: &vertices,
                    bp: &bp,
                    tev_registers: &registers,
                    xf: &xf,
                    guest_ram: None,
                    tlut: None,
                    target: GxRenderTarget {
                        width: 8,
                        height: 8,
                        color: &mut color,
                        depth24: &mut depth,
                    },
                })
                .unwrap();
            assert_eq!(color[2 * 8 + 2], expected);
            assert_eq!(
                depth[2 * 8 + 2],
                if threshold == 128 { 4 } else { MAX_DEPTH }
            );
        }
    }

    #[test]
    fn clips_a_perspective_triangle_to_the_near_plane_before_dividing() {
        let (mut bp, mut xf) = state();
        bp[0] |= CULL_BACK << CULL_SHIFT;
        // Near and far eye-space distances of 1 and 3, with w = -eye_z.
        xf[0x1020..0x1026].copy_from_slice(&[1.0_f32, 0.0, 1.0, 0.0, -0.5, -1.5].map(f32::to_bits));
        xf[0x1026] = 0;
        let mut vertices = triangle();
        for (vertex, position) in
            vertices
                .iter_mut()
                .zip([[-0.75, 0.25, -0.5], [0.5, 1.0, -2.0], [-1.5, -1.0, -2.0]])
        {
            vertex.position = Some(position);
        }

        let mut color = [[0; 4]; 64];
        let mut depth = [MAX_DEPTH; 64];
        let mut renderer = GxSoftwareRenderer::default();
        renderer
            .draw(GxDraw {
                topology: GxTopology::Triangles,
                vertices: &vertices,
                bp: &bp,
                tev_registers: &GxTevRegisters::default(),
                xf: &xf,
                guest_ram: None,
                tlut: None,
                target: GxRenderTarget {
                    width: 8,
                    height: 8,
                    color: &mut color,
                    depth24: &mut depth,
                },
            })
            .unwrap();
        assert_eq!(color[2 * 8 + 2], [0; 4], "in front of the near plane");
        assert_eq!(depth[2 * 8 + 2], MAX_DEPTH);
        assert_eq!(color[3 * 8 + 3], [146, 55, 55, 255]);
        assert_eq!(depth[3 * 8 + 3], 1);
    }

    #[test]
    fn culls_transformed_winding_for_both_viewport_height_signs() {
        let (mut bp, mut xf) = state();
        let vertices = triangle();
        let mut renderer = GxSoftwareRenderer::default();
        for height in [-4.0_f32, 4.0] {
            xf[0x101b] = height.to_bits();
            for reflected in [false, true] {
                let scale = if reflected { -1.0_f32 } else { 1.0 };
                xf[12] = scale.to_bits();
                xf[15] = (scale * 0.5).to_bits();
                let clockwise = (height < 0.0) ^ reflected;
                for mode in 0..=3 {
                    bp[0] = (1 << 4) | (mode << CULL_SHIFT);
                    let mut color = [[0; 4]; 64];
                    let mut depth = [MAX_DEPTH; 64];
                    renderer
                        .draw(GxDraw {
                            topology: GxTopology::Triangles,
                            vertices: &vertices,
                            bp: &bp,
                            tev_registers: &GxTevRegisters::default(),
                            xf: &xf,
                            guest_ram: None,
                            tlut: None,
                            target: GxRenderTarget {
                                width: 8,
                                height: 8,
                                color: &mut color,
                                depth24: &mut depth,
                            },
                        })
                        .unwrap();
                    let visible = match mode {
                        0 => true,
                        CULL_BACK => clockwise,
                        CULL_FRONT => !clockwise,
                        _ => false,
                    };
                    assert_eq!(
                        color.iter().any(|pixel| *pixel != [0; 4]),
                        visible,
                        "mode {mode}, viewport height {height}, reflection {reflected}",
                    );
                    assert_eq!(depth.iter().any(|pixel| *pixel != MAX_DEPTH), visible);
                }
            }
        }
    }

    #[test]
    fn clips_against_each_view_frustum_plane_and_rejects_outside_triangles() {
        let inside = ClipVertex {
            position: [0.0, 0.0, -0.5, 1.0],
            color: [0.0; 4],
            uv: [[0.0; 2]; 2],
        };
        let other_inside = ClipVertex {
            position: [0.25, 0.25, -0.5, 1.0],
            color: [0.0; 4],
            uv: [[0.0; 2]; 2],
        };
        for (index, (plane, position)) in CLIP_PLANES
            .into_iter()
            .zip([
                [-2.0, 0.0, -0.5, 1.0],
                [2.0, 0.0, -0.5, 1.0],
                [0.0, -2.0, -0.5, 1.0],
                [0.0, 2.0, -0.5, 1.0],
                [0.0, 0.0, -2.0, 1.0],
                [0.0, 0.0, 1.0, 1.0],
            ])
            .enumerate()
        {
            let outside = ClipVertex {
                position,
                color: [1.0; 4],
                uv: [[0.0; 2]; 2],
            };
            assert_eq!(outside.outcode(), 1 << index);
            let mut clipped = [inside; MAX_CLIPPED_VERTICES];
            assert_eq!(
                clip_polygon(&[inside, outside, other_inside], &mut clipped, plane),
                4
            );
            assert!(
                clipped[..4]
                    .iter()
                    .all(|vertex| vertex.plane_distance(plane).abs() < 1e-12
                        || vertex.outcode() == 0)
            );
            assert_eq!(clip_polygon(&[outside; 3], &mut clipped, plane), 0);
        }
    }

    #[test]
    fn classifies_clip_boundaries_like_the_plane_equations() {
        let tiny = f64::from_bits(1);
        let values = [-f64::MAX, -1.0, -tiny, -0.0, 0.0, tiny, 1.0, f64::MAX];
        for x in values {
            for y in values {
                for z in values {
                    for w in values {
                        let vertex = ClipVertex {
                            position: [x, y, z, w],
                            color: [0.0; 4],
                            uv: [[0.0; 2]; 2],
                        };
                        let equations =
                            CLIP_PLANES
                                .into_iter()
                                .enumerate()
                                .fold(0, |mask, (bit, plane)| {
                                    mask | (u8::from(vertex.plane_distance(plane) < 0.0) << bit)
                                });
                        assert_eq!(
                            vertex.outcode(),
                            equations,
                            "position {:?}",
                            vertex.position
                        );
                    }
                }
            }
        }
    }

    #[test]
    #[ignore = "device-free benchmark; run with cargo test --release bench_frustum_clipping -- --ignored --nocapture"]
    fn bench_frustum_clipping() {
        use std::{hint::black_box, time::Instant};

        let (mut bp, mut xf) = state();
        bp[0x20] = (342 << 12) | 342;
        bp[0x21] = (343 << 12) | 343;
        bp[0x40] = 1 | (7 << 1) | 16;
        xf[0x101a..0x1020]
            .copy_from_slice(&[1.0_f32, -1.0, 8.0, 343.0, 343.0, 8.0].map(f32::to_bits));
        let mut color = [[0; 4]; 4];
        let mut depth = [MAX_DEPTH; 4];
        let mut draw = GxDraw {
            topology: GxTopology::Triangles,
            vertices: &[],
            bp: &bp,
            tev_registers: &GxTevRegisters::default(),
            xf: &xf,
            guest_ram: None,
            tlut: None,
            target: GxRenderTarget {
                width: 2,
                height: 2,
                color: &mut color,
                depth24: &mut depth,
            },
        };
        let state = DrawState::from_draw(&draw).unwrap();
        let triangle = [
            ([-3.0, 0.75, -0.5, 1.0], [255.0, 0.0, 0.0, 255.0]),
            ([2.75, 3.0, -0.5, 1.0], [0.0, 255.0, 0.0, 255.0]),
            ([1.5, -3.0, -0.5, 1.0], [0.0, 0.0, 255.0, 255.0]),
        ]
        .map(|(position, color)| ClipVertex {
            position,
            color,
            uv: [[0.0; 2]; 2],
        });
        assert_eq!(
            triangle.into_iter().fold(0, |mask, v| mask | v.outcode()),
            0xf
        );
        let inside = triangle.map(|mut vertex| {
            vertex.position[0] *= 0.25;
            vertex.position[1] *= 0.25;
            vertex
        });
        let outside = triangle.map(|mut vertex| {
            vertex.position[0] = -3.0;
            vertex
        });
        for (name, vertices, expected_color, expected_depth) in [
            (
                "four-plane clipping",
                triangle,
                [
                    [132, 66, 57, 255],
                    [83, 97, 75, 255],
                    [122, 30, 103, 255],
                    [73, 60, 121, 255],
                ],
                [4; 4],
            ),
            (
                "wholly inside",
                inside,
                [[0; 4], [26, 196, 33, 255], [0; 4], [0; 4]],
                [MAX_DEPTH, 4, MAX_DEPTH, MAX_DEPTH],
            ),
            ("wholly outside", outside, [[0; 4]; 4], [MAX_DEPTH; 4]),
        ] {
            draw.target.color.fill([0; 4]);
            draw.target.depth24.fill(MAX_DEPTH);
            let mut timings = [0.0; 7];
            for sample in &mut timings {
                let start = Instant::now();
                for _ in 0..50_000 {
                    state.clip_and_rasterize(black_box(vertices), black_box(&mut draw.target));
                }
                *sample = start.elapsed().as_secs_f64() * 1e9 / 50_000.0;
            }
            timings.sort_by(f64::total_cmp);
            assert_eq!(draw.target.color, expected_color);
            assert_eq!(draw.target.depth24, expected_depth);
            println!("{name}: {:.1} ns median", timings[3]);
        }
    }

    #[test]
    fn rejects_an_unsupported_draw_before_changing_the_target() {
        let (mut bp, xf) = state();
        let mut vertices = triangle().repeat(2);
        vertices[5].position = Some([f32::NAN, 0.5, -0.5]);
        let mut color = [[0; 4]; 64];
        let mut depth = [MAX_DEPTH; 64];
        let mut renderer = GxSoftwareRenderer::default();
        let mut draw = |bp: &[u32; 256]| {
            renderer.draw(GxDraw {
                topology: GxTopology::Triangles,
                vertices: &vertices,
                bp,
                tev_registers: &GxTevRegisters::default(),
                xf: &xf,
                guest_ram: None,
                tlut: None,
                target: GxRenderTarget {
                    width: 8,
                    height: 8,
                    color: &mut color,
                    depth24: &mut depth,
                },
            })
        };
        assert_eq!(draw(&bp), Err("GX software nonfinite vertex coordinates"));
        bp[0xc0] = (bp[0xc0] & !15) | 8;
        assert_eq!(
            draw(&bp),
            Err("GX software TEV requires an enabled texture map and coordinate 0 or 1")
        );
        assert_eq!(color, [[0; 4]; 64]);
        assert_eq!(depth, [MAX_DEPTH; 64]);
    }
}
