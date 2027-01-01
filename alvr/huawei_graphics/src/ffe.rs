use crate::HUAWEI_STREAM_FRAGMENT_SHADER;
use alvr_common::{
    AlvrFoveatedEncodingParams,
    glam::{UVec2, Vec2},
};
use std::fmt::Write;

fn format_glsl_float(value: f32) -> String {
    assert!(
        value.is_finite(),
        "non-finite FFE shader constant: {value:?}"
    );
    format!("{value:?}")
}

#[derive(Clone, Copy, Debug)]
struct EyeFfeConstants {
    c1: Vec2,
    lo_bound: Vec2,
    hi_bound: Vec2,
    a_left: Vec2,
    b_left: Vec2,
    a_right: Vec2,
    b_right: Vec2,
    c_right: Vec2,
}

fn compute_eye_constants(
    center_size: Vec2,
    edge_ratio: Vec2,
    center_shift: Vec2,
) -> (Vec2, EyeFfeConstants) {
    let c0 = (1.0 - center_size) * 0.5;
    let c2 = (edge_ratio - 1.0) * center_size + 1.0;

    let c1 = (edge_ratio - 1.0) * c0 * (center_shift + 1.0) / edge_ratio;
    let lo_bound = c0 * (center_shift + 1.0);
    let hi_bound = c0 * (center_shift - 1.0) + 1.0;
    let lo_bound_c = c0 * (center_shift + 1.0) / c2;
    let hi_bound_c = c0 * (center_shift - 1.0) / c2 + 1.0;

    let a_left = c2 * (1.0 - edge_ratio) / (edge_ratio * lo_bound_c);
    let b_left = (c1 + c2 * lo_bound_c) / lo_bound_c;

    let a_right = c2 * (edge_ratio - 1.0) / (edge_ratio * (1.0 - hi_bound_c));
    let b_right = (c2 - edge_ratio * c1 - 2.0 * edge_ratio * c2
        + c2 * edge_ratio * (1.0 - hi_bound_c)
        + edge_ratio)
        / (edge_ratio * (1.0 - hi_bound_c));
    let c_right = (c2 * edge_ratio - c2) * (c1 - hi_bound_c + c2 * hi_bound_c)
        / (edge_ratio * (1.0 - hi_bound_c) * (1.0 - hi_bound_c));

    (
        c2,
        EyeFfeConstants {
            c1,
            lo_bound,
            hi_bound,
            a_left,
            b_left,
            a_right,
            b_right,
            c_right,
        },
    )
}

#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn build_huawei_stream_fragment_shader(
    base_view_resolution: UVec2,
    foveated_encoding: Option<AlvrFoveatedEncodingParams>,
    fix_limited_range: bool,
) -> String {
    let mut defines = String::new();

    if fix_limited_range {
        writeln!(defines, "#define FIX_LIMITED_RANGE").unwrap();
    }

    let encoded_view_resolution = if let Some(params) = foveated_encoding {
        let view_ratio = Vec2::from_array(params.view_ratio);
        let center_size = Vec2::from_array(params.center_size);
        let edge_ratio = Vec2::from_array(params.edge_ratio);
        let left_shift = Vec2::from_array(params.center_shifts[0]);
        let right_shift = Vec2::from_array(params.center_shifts[1]);

        let (c2, left) = compute_eye_constants(center_size, edge_ratio, left_shift);
        let (_, right) = compute_eye_constants(center_size, edge_ratio, right_shift);

        writeln!(defines, "#define ENABLE_FFE").unwrap();
        writeln!(
            defines,
            "#define VIEW_WIDTH_RATIO {}",
            format_glsl_float(view_ratio.x)
        )
        .unwrap();
        writeln!(
            defines,
            "#define VIEW_HEIGHT_RATIO {}",
            format_glsl_float(view_ratio.y)
        )
        .unwrap();
        writeln!(
            defines,
            "#define EDGE_X_RATIO {}",
            format_glsl_float(edge_ratio.x)
        )
        .unwrap();
        writeln!(
            defines,
            "#define EDGE_Y_RATIO {}",
            format_glsl_float(edge_ratio.y)
        )
        .unwrap();
        writeln!(defines, "#define C2_X {}", format_glsl_float(c2.x)).unwrap();
        writeln!(defines, "#define C2_Y {}", format_glsl_float(c2.y)).unwrap();

        for (tag, eye) in [("L", left), ("R", right)] {
            writeln!(
                defines,
                "#define C1_{tag}_X {}",
                format_glsl_float(eye.c1.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define C1_{tag}_Y {}",
                format_glsl_float(eye.c1.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define LO_BOUND_{tag}_X {}",
                format_glsl_float(eye.lo_bound.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define LO_BOUND_{tag}_Y {}",
                format_glsl_float(eye.lo_bound.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define HI_BOUND_{tag}_X {}",
                format_glsl_float(eye.hi_bound.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define HI_BOUND_{tag}_Y {}",
                format_glsl_float(eye.hi_bound.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define A_LEFT_{tag}_X {}",
                format_glsl_float(eye.a_left.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define A_LEFT_{tag}_Y {}",
                format_glsl_float(eye.a_left.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define B_LEFT_{tag}_X {}",
                format_glsl_float(eye.b_left.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define B_LEFT_{tag}_Y {}",
                format_glsl_float(eye.b_left.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define A_RIGHT_{tag}_X {}",
                format_glsl_float(eye.a_right.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define A_RIGHT_{tag}_Y {}",
                format_glsl_float(eye.a_right.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define B_RIGHT_{tag}_X {}",
                format_glsl_float(eye.b_right.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define B_RIGHT_{tag}_Y {}",
                format_glsl_float(eye.b_right.y)
            )
            .unwrap();
            writeln!(
                defines,
                "#define C_RIGHT_{tag}_X {}",
                format_glsl_float(eye.c_right.x)
            )
            .unwrap();
            writeln!(
                defines,
                "#define C_RIGHT_{tag}_Y {}",
                format_glsl_float(eye.c_right.y)
            )
            .unwrap();
        }

        UVec2::from_array(params.encoded_view_resolution)
    } else {
        base_view_resolution
    };

    // Inset per-eye horizontal sampling bounds by half an encoded texel so GL_LINEAR
    // filtering never bleeds across the stereo center seam at stereo_uv.x == 0.5.
    let half_texel_x = if encoded_view_resolution.x > 0 {
        0.5 / encoded_view_resolution.x as f32
    } else {
        0.0
    };
    writeln!(
        defines,
        "#define EYE_X_MIN {}",
        format_glsl_float(half_texel_x)
    )
    .unwrap();
    writeln!(
        defines,
        "#define EYE_X_MAX {}",
        format_glsl_float(1.0 - half_texel_x)
    )
    .unwrap();

    let mut fragment_lines: Vec<&str> = HUAWEI_STREAM_FRAGMENT_SHADER.lines().collect();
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

    #[test]
    fn ffe_shader_contains_expected_defines_and_seam_guards() {
        let view_res = UVec2::new(1552, 1552);
        let params = AlvrFoveatedEncodingParams {
            encoded_view_resolution: [928, 832],
            view_ratio: [0.98, 0.99],
            center_size: [0.45, 0.4],
            center_shifts: [[0.4, 0.1], [0.4, 0.1]],
            edge_ratio: [4.0, 5.0],
        };

        let shader = build_huawei_stream_fragment_shader(view_res, Some(params), true);
        assert!(
            shader.starts_with(
                "#version 300 es\n#extension GL_OES_EGL_image_external_essl3 : enable\n"
            )
        );
        assert!(shader.contains("#define FIX_LIMITED_RANGE"));
        assert!(shader.contains("#define ENABLE_FFE"));
        assert!(shader.contains("#define C1_L_X "));
        assert!(shader.contains("#define C1_R_X "));
        assert!(shader.contains("#define EYE_X_MIN "));
        assert!(shader.contains("#define EYE_X_MAX "));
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
}
