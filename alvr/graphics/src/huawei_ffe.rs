use super::stream::foveated_encoding_shader_constants;
use alvr_common::glam::UVec2;
use alvr_session::FoveatedEncodingConfig;
use std::fmt::Write;

const HUAWEI_STREAM_FRAGMENT_TEMPLATE: &str =
    include_str!("../resources/huawei_stream_fragment.glsl");

fn format_glsl_float(value: f64) -> String {
    let value = value as f32;
    assert!(
        value.is_finite(),
        "non-finite FFE shader constant: {value:?}"
    );
    format!("{value:?}")
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub(crate) fn build_huawei_stream_fragment_shader(
    base_view_resolution: UVec2,
    foveated_encoding: Option<FoveatedEncodingConfig>,
    fix_limited_range: bool,
) -> String {
    let mut defines = String::new();

    if fix_limited_range {
        writeln!(defines, "#define FIX_LIMITED_RANGE").unwrap();
    }

    let encoded_view_resolution = if let Some(config) = foveated_encoding {
        let (encoded_res, constants) =
            foveated_encoding_shader_constants(base_view_resolution, config);

        let mut sorted_constants: Vec<(String, f64)> = constants.into_iter().collect();
        sorted_constants.sort_by(|(a, _), (b, _)| a.cmp(b));

        for (name, value) in sorted_constants {
            if name == "ENABLE_FFE" {
                writeln!(defines, "#define ENABLE_FFE").unwrap();
            } else {
                writeln!(defines, "#define {name} {}", format_glsl_float(value)).unwrap();
            }
        }

        encoded_res
    } else {
        base_view_resolution
    };

    // Inset per-eye horizontal sampling bounds by half an encoded texel so GL_LINEAR
    // filtering never bleeds across the stereo center seam at stereo_uv.x == 0.5.
    let half_texel_x = if encoded_view_resolution.x > 0 {
        0.5 / encoded_view_resolution.x as f64
    } else {
        0.0
    };
    writeln!(defines, "#define EYE_X_MIN {}", format_glsl_float(half_texel_x)).unwrap();
    writeln!(
        defines,
        "#define EYE_X_MAX {}",
        format_glsl_float(1.0 - half_texel_x)
    )
    .unwrap();

    let mut fragment_lines: Vec<&str> = HUAWEI_STREAM_FRAGMENT_TEMPLATE.lines().collect();
    // Insert preprocessor defines after `#version 300 es` and `#extension ...`.
    let insert_idx = fragment_lines
        .iter()
        .position(|line| !line.starts_with("#version") && !line.starts_with("#extension"))
        .unwrap_or(fragment_lines.len());
    let defines_block = format!("#line 0 1\n{}", defines.trim_end());
    fragment_lines.insert(insert_idx, &defines_block);

    fragment_lines.join("\n")
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::glam::Vec2;
    use std::collections::HashMap;

    fn default_ffe_config() -> FoveatedEncodingConfig {
        FoveatedEncodingConfig {
            force_enable: false,
            center_size_x: 0.45,
            center_size_y: 0.4,
            center_shift_x: 0.4,
            center_shift_y: 0.1,
            edge_ratio_x: 4.0,
            edge_ratio_y: 5.0,
        }
    }

    /// Reference CPU implementation of `huawei_stream_fragment.glsl` inverse-UV math.
    fn eval_huawei_gles_stereo_uv(
        eye_uv: Vec2,
        view_idx: usize,
        encoded_eye_width: u32,
        constants: Option<&HashMap<String, f64>>,
    ) -> Vec2 {
        let mut corrected = eye_uv;

        if let Some(c) = constants {
            let get = |k: &str| c[k] as f32;
            let view_size_ratio = Vec2::new(get("VIEW_WIDTH_RATIO"), get("VIEW_HEIGHT_RATIO"));
            let edge_ratio = Vec2::new(get("EDGE_X_RATIO"), get("EDGE_Y_RATIO"));
            let c1 = Vec2::new(get("C1_X"), get("C1_Y"));
            let c2 = Vec2::new(get("C2_X"), get("C2_Y"));
            let lo_bound = Vec2::new(get("LO_BOUND_X"), get("LO_BOUND_Y"));
            let hi_bound = Vec2::new(get("HI_BOUND_X"), get("HI_BOUND_Y"));
            let a_left = Vec2::new(get("A_LEFT_X"), get("A_LEFT_Y"));
            let b_left = Vec2::new(get("B_LEFT_X"), get("B_LEFT_Y"));
            let a_right = Vec2::new(get("A_RIGHT_X"), get("A_RIGHT_Y"));
            let b_right = Vec2::new(get("B_RIGHT_X"), get("B_RIGHT_Y"));
            let c_right = Vec2::new(get("C_RIGHT_X"), get("C_RIGHT_Y"));

            if view_idx == 1 {
                corrected.x = 1.0 - corrected.x;
            }

            if corrected.x < lo_bound.x {
                let disc = (b_left.x * b_left.x + 4.0 * a_left.x * corrected.x).max(0.0);
                corrected.x = (-b_left.x + disc.sqrt()) / (2.0 * a_left.x);
            } else if corrected.x > hi_bound.x {
                let disc =
                    (b_right.x * b_right.x - 4.0 * (c_right.x - a_right.x * corrected.x)).max(0.0);
                corrected.x = (-b_right.x + disc.sqrt()) / (2.0 * a_right.x);
            } else {
                corrected.x = (corrected.x - c1.x) * edge_ratio.x / c2.x;
            }

            if corrected.y < lo_bound.y {
                let disc = (b_left.y * b_left.y + 4.0 * a_left.y * corrected.y).max(0.0);
                corrected.y = (-b_left.y + disc.sqrt()) / (2.0 * a_left.y);
            } else if corrected.y > hi_bound.y {
                let disc =
                    (b_right.y * b_right.y - 4.0 * (c_right.y - a_right.y * corrected.y)).max(0.0);
                corrected.y = (-b_right.y + disc.sqrt()) / (2.0 * a_right.y);
            } else {
                corrected.y = (corrected.y - c1.y) * edge_ratio.y / c2.y;
            }

            corrected *= view_size_ratio;

            if view_idx == 1 {
                corrected.x = 1.0 - corrected.x;
            }
        }

        let half_texel_x = 0.5 / encoded_eye_width as f32;
        corrected.x = corrected.x.clamp(half_texel_x, 1.0 - half_texel_x);
        corrected.y = corrected.y.clamp(0.0, 1.0);

        Vec2::new((corrected.x + view_idx as f32) * 0.5, corrected.y)
    }

    /// Reference CPU implementation of `stream.wgsl` per-eye FFE inverse-UV math.
    fn eval_wgsl_eye_uv(uv: Vec2, view_idx: usize, c: &HashMap<String, f64>) -> Vec2 {
        let get = |k: &str| c[k] as f32;
        let view_size_ratio = Vec2::new(get("VIEW_WIDTH_RATIO"), get("VIEW_HEIGHT_RATIO"));
        let edge_ratio = Vec2::new(get("EDGE_X_RATIO"), get("EDGE_Y_RATIO"));
        let c1 = Vec2::new(get("C1_X"), get("C1_Y"));
        let c2 = Vec2::new(get("C2_X"), get("C2_Y"));
        let lo_bound = Vec2::new(get("LO_BOUND_X"), get("LO_BOUND_Y"));
        let hi_bound = Vec2::new(get("HI_BOUND_X"), get("HI_BOUND_Y"));
        let a_left = Vec2::new(get("A_LEFT_X"), get("A_LEFT_Y"));
        let b_left = Vec2::new(get("B_LEFT_X"), get("B_LEFT_Y"));
        let a_right = Vec2::new(get("A_RIGHT_X"), get("A_RIGHT_Y"));
        let b_right = Vec2::new(get("B_RIGHT_X"), get("B_RIGHT_Y"));
        let c_right = Vec2::new(get("C_RIGHT_X"), get("C_RIGHT_Y"));

        let mut corrected = uv;
        if view_idx == 1 {
            corrected.x = 1.0 - corrected.x;
        }

        let center = (corrected - c1) * edge_ratio / c2;
        let left_edge = (-b_left + (b_left * b_left + 4.0 * a_left * corrected).map(f32::sqrt))
            / (2.0 * a_left);
        let right_edge = (-b_right
            + (b_right * b_right - 4.0 * (c_right - a_right * corrected)).map(f32::sqrt))
            / (2.0 * a_right);

        corrected.x = if corrected.x < lo_bound.x {
            left_edge.x
        } else if corrected.x > hi_bound.x {
            right_edge.x
        } else {
            center.x
        };

        corrected.y = if corrected.y < lo_bound.y {
            left_edge.y
        } else if corrected.y > hi_bound.y {
            right_edge.y
        } else {
            center.y
        };

        corrected *= view_size_ratio;
        if view_idx == 1 {
            corrected.x = 1.0 - corrected.x;
        }

        corrected
    }

    #[test]
    fn default_1552_ffe_shader_defines_and_encoded_resolution() {
        let view_res = UVec2::new(1552, 1552);
        let config = default_ffe_config();
        let (encoded_res, constants) = foveated_encoding_shader_constants(view_res, config.clone());
        assert_eq!(encoded_res, UVec2::new(928, 832));
        assert_eq!(encoded_res.x % 32, 0);
        assert_eq!(encoded_res.y % 32, 0);

        let shader = build_huawei_stream_fragment_shader(view_res, Some(config), true);
        assert!(shader.starts_with("#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : enable\n"));
        assert!(shader.contains("#define FIX_LIMITED_RANGE"));
        assert!(shader.contains("#define ENABLE_FFE"));
        assert!(shader.contains("#define EYE_X_MIN "));
        assert!(shader.contains("#define EYE_X_MAX "));
        for key in constants.keys() {
            assert!(
                shader.contains(&format!("#define {key}")),
                "missing constant define {key}"
            );
        }
    }

    #[test]
    fn linear_shader_omits_enable_ffe() {
        let view_res = UVec2::new(1552, 1552);
        let shader = build_huawei_stream_fragment_shader(view_res, None, false);
        assert!(!shader.contains("#define ENABLE_FFE"));
        assert!(!shader.contains("#define FIX_LIMITED_RANGE"));
        assert!(shader.contains("#define EYE_X_MIN "));
        assert!(shader.contains("#define EYE_X_MAX "));
    }

    #[test]
    fn ffe_inverse_uv_matches_wgsl_and_stays_inside_stereo_halves() {
        let configs = [
            default_ffe_config(),
            // Asymmetric custom center_shift configuration
            FoveatedEncodingConfig {
                force_enable: false,
                center_size_x: 0.35,
                center_size_y: 0.5,
                center_shift_x: -0.35,
                center_shift_y: 0.25,
                edge_ratio_x: 3.0,
                edge_ratio_y: 4.0,
            },
            // Zero center_shift symmetric configuration
            FoveatedEncodingConfig {
                force_enable: false,
                center_size_x: 0.5,
                center_size_y: 0.5,
                center_shift_x: 0.0,
                center_shift_y: 0.0,
                edge_ratio_x: 2.0,
                edge_ratio_y: 2.0,
            },
        ];

        let view_res = UVec2::new(1552, 1552);

        for config in configs {
            let (encoded_res, constants) = foveated_encoding_shader_constants(view_res, config);
            let lo_x = constants["LO_BOUND_X"] as f32;
            let hi_x = constants["HI_BOUND_X"] as f32;
            let lo_y = constants["LO_BOUND_Y"] as f32;
            let hi_y = constants["HI_BOUND_Y"] as f32;
            let half_texel_x = 0.5 / encoded_res.x as f32;

            let sample_xs = [
                0.0,
                0.01,
                lo_x - 1e-4,
                lo_x,
                lo_x + 1e-4,
                0.5,
                hi_x - 1e-4,
                hi_x,
                hi_x + 1e-4,
                0.99,
                1.0,
            ];
            let sample_ys = [
                0.0,
                0.01,
                lo_y - 1e-4,
                lo_y,
                lo_y + 1e-4,
                0.5,
                hi_y - 1e-4,
                hi_y,
                hi_y + 1e-4,
                0.99,
                1.0,
            ];

            for view_idx in [0, 1] {
                for &y in &sample_ys {
                    let mut prev_x = -1.0_f32;
                    for &x in &sample_xs {
                        let eye_uv = Vec2::new(x, y);
                        let stereo =
                            eval_huawei_gles_stereo_uv(eye_uv, view_idx, encoded_res.x, Some(&constants));
                        let wgsl = eval_wgsl_eye_uv(eye_uv, view_idx, &constants);

                        assert!(stereo.x.is_finite() && stereo.y.is_finite());

                        // Strictly inside the eye's stereo half with half-texel seam guard.
                        if view_idx == 0 {
                            assert!(
                                stereo.x > 0.0 && stereo.x < 0.5,
                                "left eye stereo_uv.x={} out of (0, 0.5) at {eye_uv:?}",
                                stereo.x
                            );
                        } else {
                            assert!(
                                stereo.x > 0.5 && stereo.x < 1.0,
                                "right eye stereo_uv.x={} out of (0.5, 1) at {eye_uv:?}",
                                stereo.x
                            );
                        }
                        assert!((0.0..=1.0).contains(&stereo.y));

                        // Unpack stereo_uv back to per-eye UV and compare with stream.wgsl.
                        let unpacked_x = stereo.x * 2.0 - view_idx as f32;
                        let expected_x = wgsl.x.clamp(half_texel_x, 1.0 - half_texel_x);
                        let expected_y = wgsl.y.clamp(0.0, 1.0);
                        assert!(
                            (unpacked_x - expected_x).abs() < 1e-5,
                            "view={view_idx} eye_uv={eye_uv:?}: unpacked_x={unpacked_x} != expected_x={expected_x}"
                        );
                        assert!(
                            (stereo.y - expected_y).abs() < 1e-5,
                            "view={view_idx} eye_uv={eye_uv:?}: stereo.y={} != expected_y={expected_y}",
                            stereo.y
                        );

                        // Monotonicity across x.
                        assert!(
                            stereo.x >= prev_x - 1e-6,
                            "non-monotonic x: prev={prev_x}, curr={}",
                            stereo.x
                        );
                        prev_x = stereo.x;
                    }
                }
            }

            // Right-eye X-mirroring check: left(x, y) and right(1 - x, y) must sample
            // symmetric distances from their outer stereo edges.
            for &x in &[0.1, 0.3, 0.5, 0.7, 0.9] {
                let left = eval_huawei_gles_stereo_uv(
                    Vec2::new(x, 0.5),
                    0,
                    encoded_res.x,
                    Some(&constants),
                );
                let right = eval_huawei_gles_stereo_uv(
                    Vec2::new(1.0 - x, 0.5),
                    1,
                    encoded_res.x,
                    Some(&constants),
                );
                assert!(
                    ((left.x) - (1.0 - right.x)).abs() < 1e-5,
                    "X-mirroring mismatch at x={x}: left.x={}, 1-right.x={}",
                    left.x,
                    1.0 - right.x
                );
            }
        }
    }
}
