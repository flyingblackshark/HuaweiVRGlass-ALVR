#[cfg(any(target_os = "android", test))]
pub mod activity;
pub mod input;
#[cfg(target_os = "android")]
pub mod runtime;
#[cfg(target_os = "android")]
pub mod session;

use alvr_common::{Pose, ViewParams, glam::Quat};
use openxr as xr;

/// Huawei VR Glass physical display and compositor refresh rate (HVRSDK 3.5.x).
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub const HUAWEI_REFRESH_RATE_HZ: f32 = 70.0;

/// Huawei's legacy OpenXR runtime reports its calibrated 95°x95° symmetric optical FoV.
/// Zeroing per-eye cant orientation before forwarding to `alvr_client_core::send_view_params`
/// preserves the native symmetric FoV without expanding it through the canted-view path.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn orthogonal_views_preserving_fov(views: [ViewParams; 2]) -> [ViewParams; 2] {
    views.map(|view| ViewParams {
        pose: Pose {
            orientation: Quat::IDENTITY,
            position: view.pose.position,
        },
        fov: view.fov,
    })
}

/// Maps OpenXR disconnect events to an exit reason for the Huawei outer `'render_loop`.
/// Returns `Some(reason)` when the session loop must terminate, or `None` to keep running.
#[cfg_attr(not(target_os = "android"), allow(dead_code))]
pub fn openxr_event_exit_reason(event: &xr::Event<'_>) -> Option<&'static str> {
    match event {
        xr::Event::SessionStateChanged(event) => match event.state() {
            xr::SessionState::EXITING => Some("Huawei OpenXR session state changed to EXITING"),
            xr::SessionState::LOSS_PENDING => {
                Some("Huawei OpenXR session state changed to LOSS_PENDING")
            }
            _ => None,
        },
        xr::Event::InstanceLossPending(_) => Some("Huawei OpenXR instance loss pending"),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alvr_common::{Fov, glam::Vec3};
    use std::ptr;
    use xr::sys::Handle;

    fn session_state_event(state: xr::SessionState) -> xr::sys::EventDataSessionStateChanged {
        xr::sys::EventDataSessionStateChanged {
            ty: xr::sys::EventDataSessionStateChanged::TYPE,
            next: ptr::null(),
            session: xr::sys::Session::NULL,
            state,
            time: xr::Time::from_nanos(0),
        }
    }

    #[test]
    fn preserves_symmetric_95_deg_fov_and_zeros_eye_orientation() {
        let half_fov = 47.5_f32.to_radians();
        let fov = Fov {
            left: -half_fov,
            right: half_fov,
            up: half_fov,
            down: -half_fov,
        };
        let input = [
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(0.1),
                    position: Vec3::new(-0.032, 0.0, 0.0),
                },
                fov,
            },
            ViewParams {
                pose: Pose {
                    orientation: Quat::from_rotation_y(-0.1),
                    position: Vec3::new(0.032, 0.0, 0.0),
                },
                fov,
            },
        ];

        let output = orthogonal_views_preserving_fov(input);
        for eye in 0..2 {
            assert_eq!(output[eye].pose.orientation, Quat::IDENTITY);
            assert_eq!(output[eye].pose.position, input[eye].pose.position);
            assert_eq!(output[eye].fov.left, -half_fov);
            assert_eq!(output[eye].fov.right, half_fov);
            assert_eq!(output[eye].fov.up, half_fov);
            assert_eq!(output[eye].fov.down, -half_fov);
        }
    }

    #[test]
    fn openxr_disconnect_events_exit_render_loop() {
        for state in [xr::SessionState::EXITING, xr::SessionState::LOSS_PENDING] {
            let raw = session_state_event(state);
            let event =
                xr::Event::SessionStateChanged(unsafe { xr::SessionStateChanged::new(&raw) });
            assert!(
                openxr_event_exit_reason(&event).is_some(),
                "expected {state:?} to exit the Huawei render loop"
            );
        }

        let raw_instance_loss = xr::sys::EventDataInstanceLossPending {
            ty: xr::sys::EventDataInstanceLossPending::TYPE,
            next: ptr::null(),
            loss_time: xr::Time::from_nanos(0),
        };
        let instance_loss_event = xr::Event::InstanceLossPending(unsafe {
            xr::InstanceLossPending::new(&raw_instance_loss)
        });
        assert!(openxr_event_exit_reason(&instance_loss_event).is_some());
    }

    #[test]
    fn openxr_non_disconnect_events_keep_render_loop_running() {
        for state in [
            xr::SessionState::UNKNOWN,
            xr::SessionState::IDLE,
            xr::SessionState::READY,
            xr::SessionState::SYNCHRONIZED,
            xr::SessionState::VISIBLE,
            xr::SessionState::FOCUSED,
            xr::SessionState::STOPPING,
        ] {
            let raw = session_state_event(state);
            let event =
                xr::Event::SessionStateChanged(unsafe { xr::SessionStateChanged::new(&raw) });
            assert_eq!(
                openxr_event_exit_reason(&event),
                None,
                "expected {state:?} to keep the Huawei render loop running"
            );
        }

        let raw_events_lost = xr::sys::EventDataEventsLost {
            ty: xr::sys::EventDataEventsLost::TYPE,
            next: ptr::null(),
            lost_event_count: 1,
        };
        let events_lost = xr::Event::EventsLost(unsafe { xr::EventsLost::new(&raw_events_lost) });
        assert_eq!(openxr_event_exit_reason(&events_lost), None);

        let raw_ref_space = xr::sys::EventDataReferenceSpaceChangePending {
            ty: xr::sys::EventDataReferenceSpaceChangePending::TYPE,
            next: ptr::null(),
            session: xr::sys::Session::NULL,
            reference_space_type: xr::ReferenceSpaceType::STAGE,
            change_time: xr::Time::from_nanos(0),
            pose_valid: xr::sys::FALSE,
            pose_in_previous_space: xr::Posef::IDENTITY,
        };
        let ref_space_event = xr::Event::ReferenceSpaceChangePending(unsafe {
            xr::ReferenceSpaceChangePending::new(&raw_ref_space)
        });
        assert_eq!(openxr_event_exit_reason(&ref_space_event), None);

        let raw_interaction = xr::sys::EventDataInteractionProfileChanged {
            ty: xr::sys::EventDataInteractionProfileChanged::TYPE,
            next: ptr::null(),
            session: xr::sys::Session::NULL,
        };
        let interaction_event = xr::Event::InteractionProfileChanged(unsafe {
            xr::InteractionProfileChanged::new(&raw_interaction)
        });
        assert_eq!(openxr_event_exit_reason(&interaction_event), None);
    }
}
