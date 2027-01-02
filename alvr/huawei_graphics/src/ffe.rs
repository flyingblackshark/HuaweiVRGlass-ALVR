use crate::HUAWEI_STREAM_FRAGMENT_SHADER;
use alvr_common::{
    AlvrFoveatedEncodingParams,
    glam::{UVec2, Vec2},
};

/// Total subdivisions distributed across the two curved peripheral regions along each axis.
///
/// Combined with the exact single-segment linear center region, this yields
/// `61 x 61` quads (`3,844` vertices, ~0.16% of 1552x1552 fragments) per eye — within the
/// 32x32..64x64 budget while keeping worst-case piecewise-linear UV error well below 0.5
/// encoded texels even under asymmetric `center_shifts` and steep `edge_ratio`.
pub const FFE_TOTAL_PERIPHERAL_SEGMENTS: usize = 60;
pub const FFE_GRID_QUADS_PER_AXIS: usize = FFE_TOTAL_PERIPHERAL_SEGMENTS + 1;

#[derive(Clone, Copy, Debug)]
struct AxisFfeConstants {
    edge_ratio: f32,
    c1: f32,
    c2: f32,
    lo_bound: f32,
    hi_bound: f32,
    lo_bound_c: f32,
    hi_bound_c: f32,
    a_left: f32,
    b_left: f32,
    a_right: f32,
    b_right: f32,
    c_right: f32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FfeGridVertex {
    pub grid_uv: [f32; 2],
}

#[derive(Clone, Debug)]
pub struct FfeGridMesh {
    pub vertices: Vec<FfeGridVertex>,
    pub indices: Vec<u16>,
}

/// Per-eye FFE shader uniform payload packed into `vec4` vectors matching
/// `huawei_stream_ffe_vertex.glsl`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FfeEyeUniforms {
    pub c1_c2: [f32; 4],
    pub lo_hi_bound: [f32; 4],
    pub lo_hi_bound_c: [f32; 4],
    pub a_b_left: [f32; 4],
    pub a_b_right: [f32; 4],
    pub c_right_left_segs: [f32; 4],
}

/// Full stereo FFE uniform payload uploaded to `huawei_stream_ffe_vertex.glsl`.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FfeUniformData {
    pub view_edge_ratio: [f32; 4],
    pub eye_x_bounds: [f32; 2],
    pub eyes: [FfeEyeUniforms; 2],
}

/// Dirty-checked per-frame FFE uniform state mirroring `alvr/graphics/src/stream.rs`.
#[derive(Clone, Debug)]
pub struct FfeUniformState {
    params: AlvrFoveatedEncodingParams,
    last_foveation_center_shifts: Option<[[f32; 2]; 2]>,
    uniforms: FfeUniformData,
}

impl FfeUniformState {
    pub fn new(params: AlvrFoveatedEncodingParams) -> Self {
        let uniforms = compute_ffe_uniform_data(params, params.center_shifts);
        Self {
            params,
            last_foveation_center_shifts: None,
            uniforms,
        }
    }

    /// Recomputes per-eye FFE uniforms only when `foveation_center_shifts` differs from the
    /// cached value. Returns `true` when uniforms were recomputed and must be uploaded to GL.
    ///
    /// When `foveation_center_shifts` is `None`, falls back to the initial negotiated
    /// `AlvrFoveatedEncodingParams::center_shifts` without re-aligning.
    pub fn update(&mut self, foveation_center_shifts: Option<[[f32; 2]; 2]>) -> bool {
        if self.last_foveation_center_shifts == foveation_center_shifts {
            return false;
        }

        let center_shifts = foveation_center_shifts.unwrap_or(self.params.center_shifts);
        self.uniforms = compute_ffe_uniform_data(self.params, center_shifts);
        self.last_foveation_center_shifts = foveation_center_shifts;
        true
    }

    pub fn uniforms(&self) -> &FfeUniformData {
        &self.uniforms
    }

    pub fn last_foveation_center_shifts(&self) -> Option<[[f32; 2]; 2]> {
        self.last_foveation_center_shifts
    }
}

fn compute_axis_constants(
    center_size: f32,
    edge_ratio: f32,
    center_shift: f32,
) -> AxisFfeConstants {
    let c0 = (1.0 - center_size) * 0.5;
    let c2 = (edge_ratio - 1.0) * center_size + 1.0;

    let c1 = (edge_ratio - 1.0) * c0 * (center_shift + 1.0) / edge_ratio;
    let lo_bound = c0 * (center_shift + 1.0);
    let hi_bound = c0 * (center_shift - 1.0) + 1.0;
    let lo_bound_c = c0 * (center_shift + 1.0) / c2;
    let hi_bound_c = c0 * (center_shift - 1.0) / c2 + 1.0;

    let (a_left, b_left) = if lo_bound_c > 0.0 {
        (
            c2 * (1.0 - edge_ratio) / (edge_ratio * lo_bound_c),
            (c1 + c2 * lo_bound_c) / lo_bound_c,
        )
    } else {
        (0.0, 1.0)
    };

    let right_span_c = 1.0 - hi_bound_c;
    let (a_right, b_right, c_right) = if right_span_c > 0.0 {
        (
            c2 * (edge_ratio - 1.0) / (edge_ratio * right_span_c),
            (c2 - edge_ratio * c1 - 2.0 * edge_ratio * c2
                + c2 * edge_ratio * right_span_c
                + edge_ratio)
                / (edge_ratio * right_span_c),
            (c2 * edge_ratio - c2) * (c1 - hi_bound_c + c2 * hi_bound_c)
                / (edge_ratio * right_span_c * right_span_c),
        )
    } else {
        (0.0, 1.0, 0.0)
    };

    AxisFfeConstants {
        edge_ratio,
        c1,
        c2,
        lo_bound,
        hi_bound,
        lo_bound_c,
        hi_bound_c,
        a_left,
        b_left,
        a_right,
        b_right,
        c_right,
    }
}

/// Allocates peripheral segments between left and right curved regions using `sqrt(width)`
/// weighting so the quadratic piecewise-linear UV error (`width / segments^2`) is balanced
/// across both sides even under strongly asymmetric `center_shifts`.
fn compute_left_peripheral_segments(c: &AxisFfeConstants, total_peripheral_segments: usize) -> f32 {
    let lo = c.lo_bound.clamp(0.0, 1.0);
    let hi = c.hi_bound.clamp(lo, 1.0);
    let left_width = lo;
    let right_width = 1.0 - hi;

    let left_segments = if left_width > 1e-6 && right_width > 1e-6 {
        let sl = left_width.sqrt();
        let sr = right_width.sqrt();
        let left = ((total_peripheral_segments as f32) * sl / (sl + sr)).round() as usize;
        left.clamp(1, total_peripheral_segments - 1)
    } else if left_width > 1e-6 {
        total_peripheral_segments
    } else {
        0
    };

    left_segments as f32
}

fn eval_inverse_ffe_1d(u: f32, c: &AxisFfeConstants) -> f32 {
    if u < c.lo_bound && c.a_left.abs() > 1e-6 {
        let disc = (c.b_left * c.b_left + 4.0 * c.a_left * u).max(0.0);
        (-c.b_left + disc.sqrt()) / (2.0 * c.a_left)
    } else if u > c.hi_bound && c.a_right.abs() > 1e-6 {
        let disc = (c.b_right * c.b_right - 4.0 * (c.c_right - c.a_right * u)).max(0.0);
        (-c.b_right + disc.sqrt()) / (2.0 * c.a_right)
    } else {
        (u - c.c1) * c.edge_ratio / c.c2
    }
}

/// Computes the half-texel-inset per-eye horizontal UV bounds `[EYE_X_MIN, EYE_X_MAX]`
/// so `GL_LINEAR` filtering never bleeds across the stereo center seam at `stereo_uv.x == 0.5`.
pub fn compute_eye_x_bounds(encoded_width: u32) -> (f32, f32) {
    let half_texel_x = if encoded_width > 0 {
        0.5 / encoded_width as f32
    } else {
        0.0
    };
    (half_texel_x, 1.0 - half_texel_x)
}

/// Computes packed `[min_stereo_u, max_stereo_u]` horizontal UV ranges for left and right eyes
/// in linear (non-FFE) streaming mode.
pub fn compute_stereo_eye_x_ranges(base_view_resolution: UVec2) -> [[f32; 2]; 2] {
    let (eye_x_min, eye_x_max) = compute_eye_x_bounds(base_view_resolution.x);
    [
        [eye_x_min * 0.5, eye_x_max * 0.5],
        [(eye_x_min + 1.0) * 0.5, (eye_x_max + 1.0) * 0.5],
    ]
}

/// Computes the per-eye vertex-shader FFE uniform payload for `params` and explicit server-aligned
/// `center_shifts` (never re-aligned on the client).
pub fn compute_ffe_uniform_data(
    params: AlvrFoveatedEncodingParams,
    center_shifts: [[f32; 2]; 2],
) -> FfeUniformData {
    let (eye_x_min, eye_x_max) = compute_eye_x_bounds(params.encoded_view_resolution[0]);
    let eyes = std::array::from_fn(|eye| {
        let cx = compute_axis_constants(
            params.center_size[0],
            params.edge_ratio[0],
            center_shifts[eye][0],
        );
        let cy = compute_axis_constants(
            params.center_size[1],
            params.edge_ratio[1],
            center_shifts[eye][1],
        );
        let left_segs_x = compute_left_peripheral_segments(&cx, FFE_TOTAL_PERIPHERAL_SEGMENTS);
        let left_segs_y = compute_left_peripheral_segments(&cy, FFE_TOTAL_PERIPHERAL_SEGMENTS);

        FfeEyeUniforms {
            c1_c2: [cx.c1, cy.c1, cx.c2, cy.c2],
            lo_hi_bound: [cx.lo_bound, cy.lo_bound, cx.hi_bound, cy.hi_bound],
            lo_hi_bound_c: [cx.lo_bound_c, cy.lo_bound_c, cx.hi_bound_c, cy.hi_bound_c],
            a_b_left: [cx.a_left, cy.a_left, cx.b_left, cy.b_left],
            a_b_right: [cx.a_right, cy.a_right, cx.b_right, cy.b_right],
            c_right_left_segs: [cx.c_right, cy.c_right, left_segs_x, left_segs_y],
        }
    });

    FfeUniformData {
        view_edge_ratio: [
            params.view_ratio[0],
            params.view_ratio[1],
            params.edge_ratio[0],
            params.edge_ratio[1],
        ],
        eye_x_bounds: [eye_x_min, eye_x_max],
        eyes,
    }
}

/// Evaluates the exact reference inverse-FFE stereo UV for a normalized screen coordinate
/// `screen_uv` in `[0, 1]^2`, preserving MediaCodec vertical inversion (`1.0 - screen_uv.y`)
/// and `[EYE_X_MIN, EYE_X_MAX]` stereo seam clamping.
pub fn eval_ffe_stereo_uv(params: AlvrFoveatedEncodingParams, eye: usize, screen_uv: Vec2) -> Vec2 {
    let view_ratio = Vec2::from_array(params.view_ratio);
    let center_size = Vec2::from_array(params.center_size);
    let edge_ratio = Vec2::from_array(params.edge_ratio);
    let center_shift = Vec2::from_array(params.center_shifts[eye]);

    let cx = compute_axis_constants(center_size.x, edge_ratio.x, center_shift.x);
    let cy = compute_axis_constants(center_size.y, edge_ratio.y, center_shift.y);

    let (eye_x_min, eye_x_max) = compute_eye_x_bounds(params.encoded_view_resolution[0]);

    let mut u_x = screen_uv.x;
    if eye == 1 {
        u_x = 1.0 - u_x;
    }
    let mut corrected_x = eval_inverse_ffe_1d(u_x, &cx) * view_ratio.x;
    if eye == 1 {
        corrected_x = 1.0 - corrected_x;
    }
    corrected_x = corrected_x.clamp(eye_x_min, eye_x_max);

    let u_y = 1.0 - screen_uv.y;
    let corrected_y = (eval_inverse_ffe_1d(u_y, &cy) * view_ratio.y).clamp(0.0, 1.0);

    Vec2::new((corrected_x + eye as f32) * 0.5, corrected_y)
}

/// Builds a single static normalized `[0, 1]^2` grid mesh uploaded once to GPU memory and shared
/// across both eyes and all dynamic `foveation_center_shifts` updates.
pub fn build_ffe_grid_mesh() -> FfeGridMesh {
    let quads = FFE_GRID_QUADS_PER_AXIS;
    let verts_per_axis = quads + 1;
    assert!(
        verts_per_axis * verts_per_axis <= u16::MAX as usize,
        "FFE grid vertex count {verts_per_axis}x{verts_per_axis} exceeds u16 index limit"
    );

    let mut vertices = Vec::with_capacity(verts_per_axis * verts_per_axis);
    for iy in 0..verts_per_axis {
        let gy = iy as f32 / quads as f32;
        for ix in 0..verts_per_axis {
            let gx = ix as f32 / quads as f32;
            vertices.push(FfeGridVertex { grid_uv: [gx, gy] });
        }
    }

    let mut indices = Vec::with_capacity(quads * quads * 6);
    for iy in 0..quads {
        for ix in 0..quads {
            let v00 = (iy * verts_per_axis + ix) as u16;
            let v10 = v00 + 1;
            let v01 = ((iy + 1) * verts_per_axis + ix) as u16;
            let v11 = v01 + 1;
            indices.extend_from_slice(&[v00, v10, v11, v00, v11, v01]);
        }
    }

    FfeGridMesh { vertices, indices }
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn build_huawei_stream_fragment_shader(fix_limited_range: bool) -> String {
    if !fix_limited_range {
        return HUAWEI_STREAM_FRAGMENT_SHADER.to_owned();
    }

    let mut fragment_lines: Vec<&str> = HUAWEI_STREAM_FRAGMENT_SHADER.lines().collect();
    let insert_idx = fragment_lines
        .iter()
        .position(|line| !line.starts_with("#version") && !line.starts_with("#extension"))
        .unwrap_or(fragment_lines.len());
    fragment_lines.insert(insert_idx, "#line 0 1\n#define FIX_LIMITED_RANGE");

    fragment_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// CPU mirror of `sample_axis_u` in `huawei_stream_ffe_vertex.glsl`.
    #[allow(clippy::too_many_arguments)]
    fn shader_sample_axis_u(
        grid_t: f32,
        lo_bound: f32,
        hi_bound: f32,
        lo_bound_c: f32,
        hi_bound_c: f32,
        a_left: f32,
        b_left: f32,
        a_right: f32,
        b_right: f32,
        c_right: f32,
        left_segs: f32,
    ) -> f32 {
        let total_periph = FFE_TOTAL_PERIPHERAL_SEGMENTS as f32;
        let grid_quads = FFE_GRID_QUADS_PER_AXIS as f32;
        let idx = (grid_t * grid_quads + 0.5).floor();
        if idx <= 0.5 {
            return 0.0;
        }
        if idx >= grid_quads - 0.5 {
            return 1.0;
        }
        let lo = lo_bound.clamp(0.0, 1.0);
        let hi = hi_bound.clamp(lo, 1.0);

        if idx <= left_segs + 0.5 {
            if left_segs > 0.5 {
                let t = (idx / left_segs).clamp(0.0, 1.0);
                if a_left.abs() > 1e-6 {
                    let v = lo_bound_c * t;
                    return (a_left * v * v + b_left * v).clamp(0.0, lo);
                }
                return lo * t;
            }
            return 0.0;
        }

        let right_segs = total_periph - left_segs;
        if right_segs > 0.5 {
            let t = ((idx - (left_segs + 1.0)) / right_segs).clamp(0.0, 1.0);
            if a_right.abs() > 1e-6 {
                let v = hi_bound_c + (1.0 - hi_bound_c) * t;
                return (a_right * v * v + b_right * v + c_right / a_right).clamp(hi, 1.0);
            }
            return hi + (1.0 - hi) * t;
        }
        1.0
    }

    /// CPU mirror of `huawei_stream_ffe_vertex.glsl::main()`, returning `(ndc_pos, stereo_uv)`.
    fn eval_ffe_vertex_shader(
        uniforms: &FfeUniformData,
        eye: usize,
        grid_uv: Vec2,
    ) -> (Vec2, Vec2) {
        let view_ratio = Vec2::new(uniforms.view_edge_ratio[0], uniforms.view_edge_ratio[1]);
        let edge_ratio = Vec2::new(uniforms.view_edge_ratio[2], uniforms.view_edge_ratio[3]);
        let e = &uniforms.eyes[eye];

        let grid_x = if eye == 1 { 1.0 - grid_uv.x } else { grid_uv.x };
        let u_x = shader_sample_axis_u(
            grid_x,
            e.lo_hi_bound[0],
            e.lo_hi_bound[2],
            e.lo_hi_bound_c[0],
            e.lo_hi_bound_c[2],
            e.a_b_left[0],
            e.a_b_left[2],
            e.a_b_right[0],
            e.a_b_right[2],
            e.c_right_left_segs[0],
            e.c_right_left_segs[2],
        );
        let screen_x = if eye == 1 { 1.0 - u_x } else { u_x };

        let grid_y = 1.0 - grid_uv.y;
        let u_y = shader_sample_axis_u(
            grid_y,
            e.lo_hi_bound[1],
            e.lo_hi_bound[3],
            e.lo_hi_bound_c[1],
            e.lo_hi_bound_c[3],
            e.a_b_left[1],
            e.a_b_left[3],
            e.a_b_right[1],
            e.a_b_right[3],
            e.c_right_left_segs[1],
            e.c_right_left_segs[3],
        );
        let screen_y = 1.0 - u_y;

        let ndc_pos = Vec2::new(screen_x * 2.0 - 1.0, screen_y * 2.0 - 1.0);

        let cx = AxisFfeConstants {
            edge_ratio: edge_ratio.x,
            c1: e.c1_c2[0],
            c2: e.c1_c2[2],
            lo_bound: e.lo_hi_bound[0],
            hi_bound: e.lo_hi_bound[2],
            lo_bound_c: e.lo_hi_bound_c[0],
            hi_bound_c: e.lo_hi_bound_c[2],
            a_left: e.a_b_left[0],
            b_left: e.a_b_left[2],
            a_right: e.a_b_right[0],
            b_right: e.a_b_right[2],
            c_right: e.c_right_left_segs[0],
        };
        let cy = AxisFfeConstants {
            edge_ratio: edge_ratio.y,
            c1: e.c1_c2[1],
            c2: e.c1_c2[3],
            lo_bound: e.lo_hi_bound[1],
            hi_bound: e.lo_hi_bound[3],
            lo_bound_c: e.lo_hi_bound_c[1],
            hi_bound_c: e.lo_hi_bound_c[3],
            a_left: e.a_b_left[1],
            b_left: e.a_b_left[3],
            a_right: e.a_b_right[1],
            b_right: e.a_b_right[3],
            c_right: e.c_right_left_segs[1],
        };

        let mut corrected_x = eval_inverse_ffe_1d(u_x, &cx) * view_ratio.x;
        if eye == 1 {
            corrected_x = 1.0 - corrected_x;
        }
        corrected_x = corrected_x.clamp(uniforms.eye_x_bounds[0], uniforms.eye_x_bounds[1]);

        let corrected_y = (eval_inverse_ffe_1d(u_y, &cy) * view_ratio.y).clamp(0.0, 1.0);
        let stereo_uv = Vec2::new((corrected_x + eye as f32) * 0.5, corrected_y);

        (ndc_pos, stereo_uv)
    }

    /// Evaluates the interpolated `stereo_uv` of a shaded grid mesh at `screen_uv` in `[0, 1]^2`
    /// using the exact triangle barycentric interpolation performed by the GPU rasterizer.
    fn sample_shaded_mesh_stereo_uv(
        shaded_vertices: &[(Vec2, Vec2)],
        indices: &[u16],
        screen_uv: Vec2,
    ) -> Vec2 {
        let p = Vec2::new(screen_uv.x * 2.0 - 1.0, screen_uv.y * 2.0 - 1.0);
        for tri in indices.as_chunks::<3>().0 {
            let (a, uv0) = shaded_vertices[tri[0] as usize];
            let (b, uv1) = shaded_vertices[tri[1] as usize];
            let (c, uv2) = shaded_vertices[tri[2] as usize];

            if p.x < a.x.min(b.x).min(c.x) - 1e-5
                || p.x > a.x.max(b.x).max(c.x) + 1e-5
                || p.y < a.y.min(b.y).min(c.y) - 1e-5
                || p.y > a.y.max(b.y).max(c.y) + 1e-5
            {
                continue;
            }

            let v0p = b - a;
            let v1p = c - a;
            let v2p = p - a;
            let denom = v0p.x * v1p.y - v1p.x * v0p.y;
            if denom.abs() < 1e-12 {
                continue;
            }
            let w1 = (v2p.x * v1p.y - v1p.x * v2p.y) / denom;
            let w2 = (v0p.x * v2p.y - v2p.x * v0p.y) / denom;
            let w0 = 1.0 - w1 - w2;

            if w0 >= -1e-5 && w1 >= -1e-5 && w2 >= -1e-5 {
                return uv0 * w0 + uv1 * w1 + uv2 * w2;
            }
        }
        panic!("screen_uv {screen_uv:?} did not fall inside any mesh triangle");
    }

    #[test]
    fn vertex_shader_ffe_matches_reference_within_half_encoded_texel_across_dynamic_shifts() {
        let grid = build_ffe_grid_mesh();
        let quad_count = grid.indices.len() / 6;
        assert!(
            (32 * 32..=64 * 64).contains(&quad_count),
            "quad count {quad_count} outside modest 32x32..64x64 range"
        );

        let base_cases = [
            AlvrFoveatedEncodingParams {
                encoded_view_resolution: [928, 832],
                view_ratio: [0.98, 0.99],
                center_size: [0.45, 0.4],
                center_shifts: [[0.4, 0.1], [0.4, 0.1]],
                edge_ratio: [4.0, 5.0],
            },
            AlvrFoveatedEncodingParams {
                encoded_view_resolution: [1552, 1552],
                view_ratio: [1.0, 1.0],
                center_size: [0.35, 0.35],
                center_shifts: [[0.3, -0.2], [0.45, 0.15]],
                edge_ratio: [6.0, 6.0],
            },
        ];

        let dynamic_shift_sets = [
            [[0.0, 0.0], [0.0, 0.0]],
            [[0.4, 0.1], [0.4, 0.1]],
            [[-0.35, 0.25], [0.5, -0.3]],
            [[0.8, -0.6], [-0.7, 0.75]],
            [[1.0, -1.0], [-1.0, 1.0]],
        ];

        for base_params in base_cases {
            let encoded_w = base_params.encoded_view_resolution[0] as f32;
            let encoded_h = base_params.encoded_view_resolution[1] as f32;
            let (eye_x_min, eye_x_max) =
                compute_eye_x_bounds(base_params.encoded_view_resolution[0]);

            for shifts in dynamic_shift_sets {
                let active_params = AlvrFoveatedEncodingParams {
                    center_shifts: shifts,
                    ..base_params
                };
                let uniforms = compute_ffe_uniform_data(base_params, shifts);

                for eye in 0..2 {
                    let shaded: Vec<(Vec2, Vec2)> = grid
                        .vertices
                        .iter()
                        .map(|v| {
                            eval_ffe_vertex_shader(&uniforms, eye, Vec2::from_array(v.grid_uv))
                        })
                        .collect();

                    let expected_min_u = (eye_x_min + eye as f32) * 0.5;
                    let expected_max_u = (eye_x_max + eye as f32) * 0.5;

                    for &(_, stereo_uv) in &shaded {
                        assert!(
                            stereo_uv.x >= expected_min_u - 1e-6
                                && stereo_uv.x <= expected_max_u + 1e-6,
                            "eye {eye} shift {shifts:?} vertex u {} outside [{expected_min_u}, {expected_max_u}]",
                            stereo_uv.x
                        );
                        assert!(
                            (0.0..=1.0).contains(&stereo_uv.y),
                            "eye {eye} shift {shifts:?} vertex v {} outside [0, 1]",
                            stereo_uv.y
                        );
                    }

                    let mut max_err_x_texels = 0.0_f32;
                    let mut max_err_y_texels = 0.0_f32;
                    let steps = 64;
                    for iy in 0..=steps {
                        let sy = iy as f32 / steps as f32;
                        for ix in 0..=steps {
                            let sx = ix as f32 / steps as f32;
                            let screen_uv = Vec2::new(sx, sy);
                            let reference = eval_ffe_stereo_uv(active_params, eye, screen_uv);
                            let interp =
                                sample_shaded_mesh_stereo_uv(&shaded, &grid.indices, screen_uv);

                            assert!(
                                interp.x >= expected_min_u - 1e-5
                                    && interp.x <= expected_max_u + 1e-5,
                                "eye {eye} interpolated u {} breached seam bounds [{expected_min_u}, {expected_max_u}]",
                                interp.x
                            );

                            // Full stereo width is 2 * encoded_w texels, so delta_stereo_u * 2 * encoded_w
                            // equals the error in encoded per-eye texels.
                            let err_x = (interp.x - reference.x).abs() * 2.0 * encoded_w;
                            let err_y = (interp.y - reference.y).abs() * encoded_h;
                            max_err_x_texels = max_err_x_texels.max(err_x);
                            max_err_y_texels = max_err_y_texels.max(err_y);
                        }
                    }

                    assert!(
                        max_err_x_texels < 0.5,
                        "eye {eye} shift {shifts:?} horizontal FFE error {max_err_x_texels} texels >= 0.5"
                    );
                    assert!(
                        max_err_y_texels < 0.5,
                        "eye {eye} shift {shifts:?} vertical FFE error {max_err_y_texels} texels >= 0.5"
                    );
                }
            }
        }
    }

    #[test]
    fn vertex_shader_ffe_aligns_with_center_bounds_for_exact_linear_center() {
        let grid = build_ffe_grid_mesh();
        let params = AlvrFoveatedEncodingParams {
            encoded_view_resolution: [928, 832],
            view_ratio: [0.98, 0.99],
            center_size: [0.45, 0.4],
            center_shifts: [[0.4, 0.1], [0.35, -0.05]],
            edge_ratio: [4.0, 5.0],
        };
        let uniforms = compute_ffe_uniform_data(params, params.center_shifts);

        for eye in 0..2 {
            let shaded: Vec<(Vec2, Vec2)> = grid
                .vertices
                .iter()
                .map(|v| eval_ffe_vertex_shader(&uniforms, eye, Vec2::from_array(v.grid_uv)))
                .collect();

            let cx = compute_axis_constants(
                params.center_size[0],
                params.edge_ratio[0],
                params.center_shifts[eye][0],
            );
            let cy = compute_axis_constants(
                params.center_size[1],
                params.edge_ratio[1],
                params.center_shifts[eye][1],
            );

            let (sx_lo, sx_hi) = if eye == 1 {
                (1.0 - cx.hi_bound, 1.0 - cx.lo_bound)
            } else {
                (cx.lo_bound, cx.hi_bound)
            };
            let (sy_lo, sy_hi) = (1.0 - cy.hi_bound, 1.0 - cy.lo_bound);

            // Midpoint of the center region must match the reference equation to float precision.
            let center = Vec2::new((sx_lo + sx_hi) * 0.5, (sy_lo + sy_hi) * 0.5);
            let reference = eval_ffe_stereo_uv(params, eye, center);
            let interp = sample_shaded_mesh_stereo_uv(&shaded, &grid.indices, center);
            assert!(
                (interp - reference).length() < 1e-5,
                "eye {eye} center region not exact: interp={interp:?}, ref={reference:?}"
            );
        }
    }

    #[test]
    fn ffe_uniform_state_updates_only_on_change_and_falls_back_to_negotiated_shifts() {
        let negotiated = [[0.37, -0.13], [0.41, 0.09]];
        let params = AlvrFoveatedEncodingParams {
            encoded_view_resolution: [928, 832],
            view_ratio: [0.98, 0.99],
            center_size: [0.45, 0.4],
            center_shifts: negotiated,
            edge_ratio: [4.0, 5.0],
        };

        let expected_negotiated = compute_ffe_uniform_data(params, negotiated);
        let mut state = FfeUniformState::new(params);
        assert_eq!(state.last_foveation_center_shifts(), None);
        assert_eq!(*state.uniforms(), expected_negotiated);

        // Absent shifts on first frame match initial cached `None` and skip recomputation.
        assert!(!state.update(None));
        assert_eq!(*state.uniforms(), expected_negotiated);

        // First dynamic shift update recomputes uniforms once; repeating it is a no-op.
        let shift_a = [[0.12, 0.22], [-0.18, 0.05]];
        let expected_a = compute_ffe_uniform_data(params, shift_a);
        assert!(state.update(Some(shift_a)));
        assert_eq!(state.last_foveation_center_shifts(), Some(shift_a));
        assert_eq!(*state.uniforms(), expected_a);
        assert!(!state.update(Some(shift_a)));

        // Second dynamic shift update recomputes uniforms again.
        let shift_b = [[-0.45, 0.3], [0.55, -0.25]];
        let expected_b = compute_ffe_uniform_data(params, shift_b);
        assert!(state.update(Some(shift_b)));
        assert_eq!(state.last_foveation_center_shifts(), Some(shift_b));
        assert_eq!(*state.uniforms(), expected_b);
        assert!(!state.update(Some(shift_b)));

        // Falling back to `None` restores the exact server-aligned negotiated shifts without
        // re-aligning them.
        assert!(state.update(None));
        assert_eq!(state.last_foveation_center_shifts(), None);
        assert_eq!(*state.uniforms(), expected_negotiated);
        assert!(!state.update(None));
    }

    #[test]
    fn linear_eye_x_ranges_preserve_half_texel_seam_guard() {
        let view_res = UVec2::new(1552, 1552);
        let ranges = compute_stereo_eye_x_ranges(view_res);
        let half_texel = 0.5 / 1552.0;

        assert!((ranges[0][0] - half_texel * 0.5).abs() < 1e-7);
        assert!((ranges[0][1] - (0.5 - half_texel * 0.5)).abs() < 1e-7);
        assert!((ranges[1][0] - (0.5 + half_texel * 0.5)).abs() < 1e-7);
        assert!((ranges[1][1] - (1.0 - half_texel * 0.5)).abs() < 1e-7);
        assert!(ranges[0][1] < 0.5);
        assert!(ranges[1][0] > 0.5);
    }

    #[test]
    fn fragment_shader_builder_only_toggles_fix_limited_range() {
        let limited = build_huawei_stream_fragment_shader(true);
        assert!(
            limited.starts_with(
                "#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : enable\n"
            )
        );
        assert!(limited.contains("#define FIX_LIMITED_RANGE"));
        assert!(!limited.contains("ENABLE_FFE"));

        let full = build_huawei_stream_fragment_shader(false);
        assert!(!full.contains("#define FIX_LIMITED_RANGE"));
        assert!(!full.contains("ENABLE_FFE"));
    }
}
