use glam::{Quat, UVec2, Vec3};
use serde::{Deserialize, Serialize};
use std::{ops::Mul, time::Duration};

// Field of view in radians
#[derive(Serialize, Deserialize, PartialEq, Debug, Clone, Copy)]
pub struct Fov {
    pub left: f32,
    pub right: f32,
    pub up: f32,
    pub down: f32,
}

impl Default for Fov {
    fn default() -> Self {
        Fov {
            left: -1.0,
            right: 1.0,
            up: 1.0,
            down: -1.0,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
pub struct Pose {
    pub orientation: Quat, // NB: default Quat is identity
    pub position: Vec3,
}

impl Pose {
    pub fn inverse(&self) -> Pose {
        let inverse_orientation = self.orientation.conjugate();
        Pose {
            orientation: inverse_orientation,
            position: inverse_orientation * -self.position,
        }
    }
}

impl Mul<Pose> for Pose {
    type Output = Pose;

    fn mul(self, rhs: Pose) -> Pose {
        Pose {
            orientation: self.orientation * rhs.orientation,
            position: self.position + self.orientation * rhs.position,
        }
    }
}

#[derive(Serialize, Deserialize, Clone, Copy, Default, Debug)]
pub struct DeviceMotion {
    pub pose: Pose,
    pub linear_velocity: Vec3,
    pub angular_velocity: Vec3,
}

impl Mul<DeviceMotion> for Pose {
    type Output = DeviceMotion;

    fn mul(self, rhs: DeviceMotion) -> DeviceMotion {
        DeviceMotion {
            pose: self * rhs.pose,
            linear_velocity: self.orientation * rhs.linear_velocity,
            angular_velocity: self.orientation * rhs.angular_velocity,
        }
    }
}

// Calculate difference ensuring maximum precision is preserved
fn difference_seconds(from: Duration, to: Duration) -> f32 {
    to.saturating_sub(from).as_secs_f32() - from.saturating_sub(to).as_secs_f32()
}

impl DeviceMotion {
    pub fn predict(&self, from_timestamp: Duration, to_timestamp: Duration) -> Self {
        let delta_time_s = difference_seconds(from_timestamp, to_timestamp);

        let delta_position = self.linear_velocity * delta_time_s;
        let delta_orientation = Quat::from_scaled_axis(self.angular_velocity * delta_time_s);

        DeviceMotion {
            pose: Pose {
                orientation: delta_orientation * self.pose.orientation,
                position: self.pose.position + delta_position,
            },
            linear_velocity: self.linear_velocity,
            angular_velocity: self.angular_velocity,
        }
    }
}

// Per eye view parameters
// todo: send together with video frame
#[derive(Serialize, Deserialize, Clone, Copy, Default)]
pub struct ViewParams {
    pub pose: Pose,
    pub fov: Fov,
}

/// Server-aligned FFR parameters shared by the encoder and client inverse transform.
#[repr(C)]
#[derive(Serialize, Deserialize, Clone, Copy, Debug, Default, PartialEq)]
pub struct FoveatedEncodingParams {
    pub encoded_view_resolution: [u32; 2],
    pub view_ratio: [f32; 2],
    pub center_size: [f32; 2],
    /// Left/right eye offsets, each in X/Y order. Consumers must not align these again.
    pub center_shifts: [[f32; 2]; 2],
    pub edge_ratio: [f32; 2],
}

/// Aligns foveated encoding parameters once during server negotiation so the encoder and client
/// share identical, non-singular parameters.
pub fn align_foveated_encoding_params(
    view_resolution: UVec2,
    center_size: [f32; 2],
    center_shift: [f32; 2],
    edge_ratio: [f32; 2],
) -> FoveatedEncodingParams {
    let mut params = FoveatedEncodingParams {
        edge_ratio,
        ..Default::default()
    };

    for (axis, resolution) in view_resolution.to_array().into_iter().enumerate() {
        let resolution = resolution as f32;
        let (center_size_axis, center_shift_axis, edge_ratio_axis) =
            (center_size[axis], center_shift[axis], edge_ratio[axis]);
        let edge_size = resolution - center_size_axis * resolution;

        // Preserve the existing C++ encoder's operation order and double intermediates.
        let aligned_center_size = (1.0
            - (edge_size as f64 / (edge_ratio_axis as f64 * 2.0)).ceil()
                * (edge_ratio_axis as f64 * 2.0)
                / resolution as f64) as f32;
        let aligned_edge_size = resolution - aligned_center_size * resolution;
        let aligned_center_shift = if !center_shift_axis.is_finite()
            || !aligned_edge_size.is_finite()
            || !edge_ratio_axis.is_finite()
            || aligned_edge_size <= 0.0
            || edge_ratio_axis <= 0.0
        {
            0.0
        } else {
            let step = edge_ratio_axis * 2.0 / aligned_edge_size;
            if !step.is_finite() || step >= 1.0 {
                0.0
            } else {
                // Reserve one alignment step on each edge to avoid singular inverse coefficients.
                // Do not replace this with division by `step`: f32 rounding can change the ceiling.
                let aligned = (center_shift_axis * aligned_edge_size / (edge_ratio_axis * 2.0))
                    .ceil()
                    * (edge_ratio_axis * 2.0)
                    / aligned_edge_size;

                aligned.clamp(-1.0 + step, 1.0 - step)
            }
        };

        let scale = (aligned_center_size as f64
            + (1.0 - aligned_center_size as f64) / edge_ratio_axis as f64)
            as f32;
        let optimized_resolution = scale * resolution;
        let encoded_resolution = (optimized_resolution / 32.0).ceil() as u32 * 32;

        params.encoded_view_resolution[axis] = encoded_resolution;
        params.view_ratio[axis] = optimized_resolution / encoded_resolution as f32;
        params.center_size[axis] = aligned_center_size;
        params.center_shifts[0][axis] = aligned_center_shift;
        params.center_shifts[1][axis] = aligned_center_shift;
    }

    params
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn align_foveated_encoding_params_produces_32_aligned_non_singular_values() {
        let params = align_foveated_encoding_params(
            UVec2::new(1600, 1600),
            [0.45, 0.4],
            [0.4, 0.1],
            [4.0, 5.0],
        );

        assert_eq!(params.encoded_view_resolution[0] % 32, 0);
        assert_eq!(params.encoded_view_resolution[1] % 32, 0);
        assert!(params.view_ratio[0] > 0.0 && params.view_ratio[0] <= 1.0);
        assert!(params.view_ratio[1] > 0.0 && params.view_ratio[1] <= 1.0);
        assert_eq!(params.center_shifts[0], params.center_shifts[1]);
        assert!(params.center_shifts[0][0].abs() < 1.0);
        assert!(params.center_shifts[0][1].abs() < 1.0);
    }

    #[test]
    fn align_foveated_encoding_params_clamps_extreme_shifts() {
        let params = align_foveated_encoding_params(
            UVec2::new(1600, 1600),
            [0.45, 0.4],
            [1.0, -1.0],
            [4.0, 5.0],
        );

        assert!(params.center_shifts[0][0] < 1.0);
        assert!(params.center_shifts[0][1] > -1.0);
    }
}
