use crate::HUAWEI_STREAM_FRAGMENT_SHADER;
use alvr_common::{
    AlvrFoveatedEncodingParams,
    glam::{UVec2, Vec2},
};

/// Total subdivisions distributed across the two curved peripheral regions along each axis.
///
/// Combined with the exact single-segment linear center region, this yields at most
/// `61 x 61` quads (`3,844` vertices, ~0.16% of 1552x1552 fragments) per eye — within the
/// 32x32..64x64 budget while keeping worst-case piecewise-linear UV error well below 0.5
/// encoded texels even under asymmetric `center_shifts` and steep `edge_ratio`.
const FFE_TOTAL_PERIPHERAL_SEGMENTS: usize = 60;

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
pub struct FfeMeshVertex {
    pub position: [f32; 2],
    pub stereo_uv: [f32; 2],
}

#[derive(Clone, Debug)]
pub struct FfeEyeMesh {
    pub vertices: Vec<FfeMeshVertex>,
    pub indices: Vec<u16>,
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

fn push_unique_sample(samples: &mut Vec<f32>, value: f32) {
    if samples.last().is_none_or(|&prev| value > prev + 1e-6) {
        samples.push(value);
    }
}

fn build_axis_u_samples(c: &AxisFfeConstants, total_peripheral_segments: usize) -> Vec<f32> {
    let mut samples = Vec::with_capacity(total_peripheral_segments + 3);
    samples.push(0.0);

    let lo = c.lo_bound.clamp(0.0, 1.0);
    let hi = c.hi_bound.clamp(lo, 1.0);
    let left_width = lo;
    let right_width = 1.0 - hi;

    let (left_segments, right_segments) = if left_width > 1e-6 && right_width > 1e-6 {
        let left = ((total_peripheral_segments as f32) * left_width / (left_width + right_width))
            .round() as usize;
        let left = left.clamp(1, total_peripheral_segments - 1);
        (left, total_peripheral_segments - left)
    } else if left_width > 1e-6 {
        (total_peripheral_segments, 0)
    } else if right_width > 1e-6 {
        (0, total_peripheral_segments)
    } else {
        (0, 0)
    };

    if left_segments > 0 {
        for k in 1..left_segments {
            let t = k as f32 / left_segments as f32;
            let u = if c.a_left.abs() > 1e-6 {
                let v = c.lo_bound_c * t;
                (c.a_left * v * v + c.b_left * v).clamp(0.0, lo)
            } else {
                lo * t
            };
            push_unique_sample(&mut samples, u);
        }
        push_unique_sample(&mut samples, lo);
    }

    if hi > lo + 1e-6 {
        push_unique_sample(&mut samples, hi);
    }

    if right_segments > 0 {
        for k in 1..right_segments {
            let t = k as f32 / right_segments as f32;
            let u = if c.a_right.abs() > 1e-6 {
                let v = c.hi_bound_c + (1.0 - c.hi_bound_c) * t;
                (c.a_right * v * v + c.b_right * v + c.c_right / c.a_right).clamp(hi, 1.0)
            } else {
                hi + (1.0 - hi) * t
            };
            push_unique_sample(&mut samples, u);
        }
    }

    if samples.last().is_none_or(|&prev| (1.0 - prev).abs() > 1e-6) {
        samples.push(1.0);
    } else if let Some(last) = samples.last_mut() {
        *last = 1.0;
    }

    samples
}

fn axis_screen_samples(c: &AxisFfeConstants, flipped: bool) -> Vec<f32> {
    let u_samples = build_axis_u_samples(c, FFE_TOTAL_PERIPHERAL_SEGMENTS);
    if flipped {
        u_samples.into_iter().rev().map(|u| 1.0 - u).collect()
    } else {
        u_samples
    }
}

/// Builds a static tessellated screen-space mesh with pre-warped, seam-clamped, and
/// half-frame-packed `stereo_uv` attributes for a single eye (`eye` in `0..2`).
pub fn build_ffe_eye_mesh(params: AlvrFoveatedEncodingParams, eye: usize) -> FfeEyeMesh {
    let view_ratio = Vec2::from_array(params.view_ratio);
    let center_size = Vec2::from_array(params.center_size);
    let edge_ratio = Vec2::from_array(params.edge_ratio);
    let center_shift = Vec2::from_array(params.center_shifts[eye]);

    let cx = compute_axis_constants(center_size.x, edge_ratio.x, center_shift.x);
    let cy = compute_axis_constants(center_size.y, edge_ratio.y, center_shift.y);
    let (eye_x_min, eye_x_max) = compute_eye_x_bounds(params.encoded_view_resolution[0]);

    let sx_samples = axis_screen_samples(&cx, eye == 1);
    let sy_samples = axis_screen_samples(&cy, true);

    let stereo_x: Vec<f32> = sx_samples
        .iter()
        .map(|&sx| {
            let u_x = if eye == 1 { 1.0 - sx } else { sx };
            let mut corrected_x = eval_inverse_ffe_1d(u_x, &cx) * view_ratio.x;
            if eye == 1 {
                corrected_x = 1.0 - corrected_x;
            }
            (corrected_x.clamp(eye_x_min, eye_x_max) + eye as f32) * 0.5
        })
        .collect();

    let stereo_y: Vec<f32> = sy_samples
        .iter()
        .map(|&sy| (eval_inverse_ffe_1d(1.0 - sy, &cy) * view_ratio.y).clamp(0.0, 1.0))
        .collect();

    let nx = sx_samples.len();
    let ny = sy_samples.len();
    assert!(
        nx * ny <= u16::MAX as usize,
        "FFE mesh vertex count {nx}x{ny} exceeds u16 index limit"
    );

    let mut vertices = Vec::with_capacity(nx * ny);
    for (iy, (&sy, &v)) in sy_samples.iter().zip(stereo_y.iter()).enumerate() {
        let _ = iy;
        let ndc_y = sy * 2.0 - 1.0;
        for (&sx, &u) in sx_samples.iter().zip(stereo_x.iter()) {
            vertices.push(FfeMeshVertex {
                position: [sx * 2.0 - 1.0, ndc_y],
                stereo_uv: [u, v],
            });
        }
    }

    let mut indices = Vec::with_capacity((nx - 1) * (ny - 1) * 6);
    for iy in 0..(ny - 1) {
        for ix in 0..(nx - 1) {
            let v00 = (iy * nx + ix) as u16;
            let v10 = v00 + 1;
            let v01 = ((iy + 1) * nx + ix) as u16;
            let v11 = v01 + 1;
            indices.extend_from_slice(&[v00, v10, v11, v00, v11, v01]);
        }
    }

    FfeEyeMesh { vertices, indices }
}

/// Builds static pre-warped FFE meshes for both eyes `[left, right]`.
pub fn build_ffe_eye_meshes(params: AlvrFoveatedEncodingParams) -> [FfeEyeMesh; 2] {
    [build_ffe_eye_mesh(params, 0), build_ffe_eye_mesh(params, 1)]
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

    /// Evaluates the interpolated `stereo_uv` of `mesh` at `screen_uv` in `[0, 1]^2`
    /// using the exact triangle barycentric interpolation performed by the GPU rasterizer.
    fn sample_mesh_stereo_uv(mesh: &FfeEyeMesh, screen_uv: Vec2) -> Vec2 {
        let p = Vec2::new(screen_uv.x * 2.0 - 1.0, screen_uv.y * 2.0 - 1.0);
        for tri in mesh.indices.as_chunks::<3>().0 {
            let v0 = mesh.vertices[tri[0] as usize];
            let v1 = mesh.vertices[tri[1] as usize];
            let v2 = mesh.vertices[tri[2] as usize];

            let a = Vec2::from_array(v0.position);
            let b = Vec2::from_array(v1.position);
            let c = Vec2::from_array(v2.position);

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
                let uv0 = Vec2::from_array(v0.stereo_uv);
                let uv1 = Vec2::from_array(v1.stereo_uv);
                let uv2 = Vec2::from_array(v2.stereo_uv);
                return uv0 * w0 + uv1 * w1 + uv2 * w2;
            }
        }
        panic!("screen_uv {screen_uv:?} did not fall inside any mesh triangle");
    }

    #[test]
    fn ffe_mesh_matches_reference_within_half_encoded_texel_across_both_eyes() {
        let cases = [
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

        for params in cases {
            let meshes = build_ffe_eye_meshes(params);
            let encoded_w = params.encoded_view_resolution[0] as f32;
            let encoded_h = params.encoded_view_resolution[1] as f32;
            let (eye_x_min, eye_x_max) = compute_eye_x_bounds(params.encoded_view_resolution[0]);

            for (eye, mesh) in meshes.iter().enumerate() {
                let quad_count = mesh.indices.len() / 6;
                assert!(
                    (32 * 32..=64 * 64).contains(&quad_count),
                    "quad count {quad_count} outside modest 32x32..64x64 range"
                );

                let expected_min_u = (eye_x_min + eye as f32) * 0.5;
                let expected_max_u = (eye_x_max + eye as f32) * 0.5;

                for v in &mesh.vertices {
                    assert!(
                        v.stereo_uv[0] >= expected_min_u - 1e-6
                            && v.stereo_uv[0] <= expected_max_u + 1e-6,
                        "eye {eye} vertex u {} outside [{expected_min_u}, {expected_max_u}]",
                        v.stereo_uv[0]
                    );
                    assert!(
                        (0.0..=1.0).contains(&v.stereo_uv[1]),
                        "eye {eye} vertex v {} outside [0, 1]",
                        v.stereo_uv[1]
                    );
                }

                let mut max_err_x_texels = 0.0_f32;
                let mut max_err_y_texels = 0.0_f32;
                let steps = 128;
                for iy in 0..=steps {
                    let sy = iy as f32 / steps as f32;
                    for ix in 0..=steps {
                        let sx = ix as f32 / steps as f32;
                        let screen_uv = Vec2::new(sx, sy);
                        let reference = eval_ffe_stereo_uv(params, eye, screen_uv);
                        let interp = sample_mesh_stereo_uv(mesh, screen_uv);

                        assert!(
                            interp.x >= expected_min_u - 1e-5 && interp.x <= expected_max_u + 1e-5,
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
                    "eye {eye} horizontal FFE error {max_err_x_texels} texels >= 0.5"
                );
                assert!(
                    max_err_y_texels < 0.5,
                    "eye {eye} vertical FFE error {max_err_y_texels} texels >= 0.5"
                );
            }
        }
    }

    #[test]
    fn ffe_mesh_aligns_with_center_bounds_for_exact_linear_center() {
        let params = AlvrFoveatedEncodingParams {
            encoded_view_resolution: [928, 832],
            view_ratio: [0.98, 0.99],
            center_size: [0.45, 0.4],
            center_shifts: [[0.4, 0.1], [0.35, -0.05]],
            edge_ratio: [4.0, 5.0],
        };

        let meshes = build_ffe_eye_meshes(params);
        for (eye, mesh) in meshes.iter().enumerate() {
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
            let interp = sample_mesh_stereo_uv(mesh, center);
            assert!(
                (interp - reference).length() < 1e-5,
                "eye {eye} center region not exact: interp={interp:?}, ref={reference:?}"
            );
        }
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
