use super::{
    HUAWEI_REFRESH_RATE_HZ, HuaweiSwapchainRenderState, ReusedFrameAction, activity,
    compute_frame_poll_deadline, input, orthogonal_views_preserving_fov, runtime,
};
use crate::{
    interaction::{self, InteractionContext, InteractionSourcesConfig},
    stream::{FrameTelemetryState, ParsedStreamConfig, compute_vsync_queue},
};
use alvr_client_core::{
    ClientCapabilities, ClientCoreContext, ClientCoreEvent,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
use alvr_common::{
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, ViewParams, error, glam::UVec2, info,
    parking_lot::RwLock, warn,
};
use alvr_huawei_graphics::{HuaweiEglContext, HuaweiFramebufferRenderer, HuaweiStreamRenderer};
use alvr_packets::TrackingData;
use alvr_system_info::Platform;
use openxr as xr;
use std::{
    ffi::c_void,
    ptr,
    rc::Rc,
    sync::Arc,
    thread,
    time::{Duration, Instant},
};

const GL_RGBA8: u32 = 0x8058;

fn create_swapchain_pair(
    xr_session: &xr::Session<xr::OpenGlEs>,
    resolution: UVec2,
    format: u32,
) -> [xr::Swapchain<xr::OpenGlEs>; 2] {
    let info = xr::SwapchainCreateInfo {
        create_flags: xr::SwapchainCreateFlags::EMPTY,
        usage_flags: xr::SwapchainUsageFlags::COLOR_ATTACHMENT | xr::SwapchainUsageFlags::SAMPLED,
        format,
        sample_count: 1,
        width: resolution.x,
        height: resolution.y,
        face_count: 1,
        array_size: 1,
        mip_count: 1,
    };

    // Huawei's legacy runtime expects each swapchain to be enumerated immediately after creation.
    let left = xr_session.create_swapchain(&info).unwrap();
    let _ = left.enumerate_images().unwrap();
    let right = xr_session.create_swapchain(&info).unwrap();
    let _ = right.enumerate_images().unwrap();

    [left, right]
}

fn render_stereo_stream(
    swapchains: &mut [xr::Swapchain<xr::OpenGlEs>; 2],
    renderer: &HuaweiStreamRenderer,
    hardware_buffer: *mut c_void,
) {
    for (eye, swapchain) in swapchains.iter_mut().enumerate() {
        swapchain.acquire_image().unwrap();
        swapchain.wait_image(xr::Duration::INFINITE).unwrap();
        unsafe { renderer.render_view(hardware_buffer, eye) };
        swapchain.release_image().unwrap();
    }
    renderer.flush();
}

/// Self-contained OpenXR session loop for Huawei VR Glass using `alvr_huawei_graphics` directly.
pub fn run(native_window: *mut c_void) {
    alvr_client_core::init_logging();

    let xr_entry = match runtime::load_openxr_entry() {
        Ok(entry) => entry,
        Err(err) => {
            error!("Failed to load Huawei OpenXR loader: {err}");
            return;
        }
    };

    let available_exts = match xr_entry.enumerate_extensions() {
        Ok(exts) => exts,
        Err(err) => {
            error!("Failed to enumerate Huawei OpenXR extensions: {err}");
            return;
        }
    };

    let mut exts = xr::ExtensionSet::default();
    exts.ext_performance_settings = available_exts.ext_performance_settings;
    exts.khr_android_create_instance = available_exts.khr_android_create_instance;
    exts.khr_convert_timespec_time = available_exts.khr_convert_timespec_time;
    exts.khr_opengl_es_enable = true;

    if activity::is_exit_requested() {
        info!("Huawei Activity requested OpenXR shutdown before instance creation");
        return;
    }

    let xr_instance = match xr_entry.create_instance(&runtime::application_info(), &exts, &[]) {
        Ok(instance) => instance,
        Err(err) => {
            error!("Failed to create Huawei OpenXR instance: {err}");
            return;
        }
    };

    let xr_system = xr_instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .unwrap();

    // Mandatory call before EGL initialization on Huawei HVRSDK 3.5.x.
    let _ = xr_instance
        .graphics_requirements::<xr::OpenGlEs>(xr_system)
        .unwrap();

    let egl_context = Rc::new(HuaweiEglContext::new(native_window));
    egl_context.make_current();

    let session_create_info = xr::opengles::SessionCreateInfo::Android {
        display: egl_context.display.as_ptr(),
        config: egl_context.config.as_ptr(),
        context: egl_context.context.as_ptr(),
    };

    let (xr_session, mut xr_frame_waiter, mut xr_frame_stream) =
        unsafe { xr_instance.create_session(xr_system, &session_create_info) }.unwrap();

    let views_config = xr_instance
        .enumerate_view_configuration_views(xr_system, xr::ViewConfigurationType::PRIMARY_STEREO)
        .unwrap();
    let default_view_resolution = UVec2::new(
        views_config[0].recommended_image_rect_width,
        views_config[0].recommended_image_rect_height,
    );
    let max_view_resolution = UVec2::new(
        views_config[0].max_image_rect_width,
        views_config[0].max_image_rect_height,
    );

    let interaction_context = Arc::new(RwLock::new(InteractionContext::new(
        xr_session.clone(),
        vec![],
        xr_system,
        Platform::HuaweiVrGlass,
    )));

    let core_ctx = Arc::new(ClientCoreContext::new(
        ClientCapabilities {
            platform: Platform::HuaweiVrGlass,
            default_view_resolution,
            max_view_resolution,
            refresh_rates: vec![HUAWEI_REFRESH_RATE_HZ],
            foveated_encoding: true,
            encoder_high_profile: true,
            encoder_10_bits: false,
            encoder_av1: false,
            prefer_10bit: false,
            preferred_encoding_gamma: 1.0,
            prefer_hdr: false,
        },
        vec![],
    ));

    let view_space = xr_session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .unwrap();
    let stage_space = xr_session
        .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
        .unwrap();

    let mut swapchains = create_swapchain_pair(&xr_session, default_view_resolution, GL_RGBA8);
    let lobby_renderer = HuaweiFramebufferRenderer::new(
        Rc::clone(&egl_context),
        default_view_resolution,
        "正在搜索电脑串流端…",
    );

    let mut stream_renderer: Option<HuaweiStreamRenderer> = None;
    let mut decoder_source: Option<VideoDecoderSource> = None;
    let mut stream_config: Option<ParsedStreamConfig> = None;
    let mut session_running = false;
    let mut event_storage = xr::EventDataBuffer::new();
    let mut last_view_params = [ViewParams::DUMMY; 2];
    let mut last_controller_poses = [Pose::default(); 2];
    let mut controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
    let mut head_velocity_estimator = input::HuaweiVelocityEstimator::default();
    let mut last_poll_timestamp: Option<Duration> = None;
    let mut frame_telemetry = FrameTelemetryState::default();
    let mut swapchain_render_state = HuaweiSwapchainRenderState::from_env();
    let mut last_palm_poses = [Pose::default(); 2];
    let mut raw_left_stick = (0.5_f32, 0.5_f32);
    let mut raw_right_stick = (0.5_f32, 0.5_f32);
    let mut view_config_sent = false;

    loop {
        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown");
            break;
        }

        while let Some(event) = xr_instance.poll_event(&mut event_storage).unwrap() {
            match event {
                xr::Event::SessionStateChanged(event) => match event.state() {
                    xr::SessionState::READY => {
                        xr_session
                            .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
                            .unwrap();
                        session_running = true;
                        core_ctx.resume();
                    }
                    xr::SessionState::STOPPING => {
                        session_running = false;
                        core_ctx.pause();
                        xr_session.end().unwrap();
                    }
                    xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                        break;
                    }
                    _ => (),
                },
                xr::Event::PerfSettingsEXT(event) => {
                    info!(
                        "Perf: from {:?} to {:?}, domain: {:?}/{:?}",
                        event.from_level(),
                        event.to_level(),
                        event.domain(),
                        event.sub_domain(),
                    );
                    core_ctx.report_openxr_perf_settings(
                        &format!("{:?}", event.domain()),
                        &format!("{:?}", event.sub_domain()),
                        crate::perf_level_to_thermal_status(event.from_level()),
                        crate::perf_level_to_thermal_status(event.to_level()),
                    );
                }
                xr::Event::InstanceLossPending(_) => break,
                _ => (),
            }
        }

        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown");
            break;
        }

        while let Some(event) = core_ctx.poll_event() {
            match event {
                ClientCoreEvent::UpdateHudMessage(message) => {
                    lobby_renderer.update_hud_message(&message);
                }
                ClientCoreEvent::StreamingStarted(config) => {
                    let parsed = ParsedStreamConfig::new(&config);
                    let resolution = alvr_graphics::compute_target_view_resolution(
                        parsed.view_resolution,
                        &parsed.upscaling,
                    );
                    swapchains = create_swapchain_pair(&xr_session, resolution, GL_RGBA8);
                    stream_renderer = Some(HuaweiStreamRenderer::new(
                        Rc::clone(&egl_context),
                        parsed.view_resolution,
                        resolution,
                        parsed.foveated_encoding_config,
                        !parsed.enable_hdr,
                    ));
                    interaction_context
                        .write()
                        .select_sources(&InteractionSourcesConfig::new(&config));
                    stream_config = Some(parsed);
                    view_config_sent = false;
                    head_velocity_estimator.reset();
                    controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
                    last_poll_timestamp = None;
                    frame_telemetry.reset();
                    swapchain_render_state.reset();
                }
                ClientCoreEvent::StreamingStopped => {
                    decoder_source = None;
                    stream_renderer = None;
                    stream_config = None;
                    head_velocity_estimator.reset();
                    controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
                    last_poll_timestamp = None;
                    frame_telemetry.reset();
                    swapchain_render_state.reset();
                    swapchains =
                        create_swapchain_pair(&xr_session, default_view_resolution, GL_RGBA8);
                }
                ClientCoreEvent::Haptics {
                    device_id,
                    duration,
                    frequency,
                    amplitude,
                } => {
                    let int_ctx = interaction_context.read();
                    let hand_idx = usize::from(device_id != *HAND_LEFT_ID);
                    if let Err(err) = int_ctx.hands_interaction[hand_idx]
                        .vibration_action
                        .apply_feedback(
                            &xr_session,
                            xr::Path::NULL,
                            &xr::HapticVibration::new()
                                .amplitude(amplitude.clamp(0.0, 1.0))
                                .frequency(frequency.max(0.0))
                                .duration(xr::Duration::from_nanos(duration.as_nanos() as i64)),
                        )
                    {
                        error!("Failed to apply Huawei haptic feedback: {err}");
                    }
                }
                ClientCoreEvent::DecoderConfig { codec, config_nal } => {
                    if let Some(renderer) = &stream_renderer {
                        renderer.clear_hardware_buffer_cache();
                    }
                    frame_telemetry.reset();
                    swapchain_render_state.reset();
                    if let Some(cfg) = &stream_config {
                        match video_decoder::create_decoder(
                            VideoDecoderConfig {
                                codec,
                                force_software_decoder: cfg.force_software_decoder,
                                max_buffering_frames: cfg.max_buffering_frames,
                                buffering_history_weight: cfg.buffering_history_weight,
                                options: cfg.decoder_options.clone(),
                                config_buffer: config_nal,
                            },
                            {
                                let core_ctx = Arc::clone(&core_ctx);
                                move |res| match res {
                                    Ok(ts) => core_ctx.report_frame_decoded(ts),
                                    Err(err) => {
                                        core_ctx.report_fatal_decoder_error(&err.to_string())
                                    }
                                }
                            },
                        ) {
                            Ok((mut sink, source)) => {
                                core_ctx.set_decoder_input_callback(Box::new(
                                    move |timestamp, buffer| -> bool {
                                        sink.push_nal(timestamp, buffer)
                                    },
                                ));
                                decoder_source = Some(source);
                            }
                            Err(err) => {
                                decoder_source = None;
                                core_ctx.report_fatal_decoder_error(&format!(
                                    "Failed to initialize video decoder: {err:#}"
                                ));
                            }
                        }
                    }
                }
                ClientCoreEvent::RealTimeConfig(_) => {}
            }
        }

        if !session_running {
            thread::sleep(Duration::from_millis(50));
            continue;
        }

        let frame_state = match xr_frame_waiter.wait() {
            Ok(state) => state,
            Err(err) => {
                error!("Huawei OpenXR frame wait failed: {err}");
                break;
            }
        };
        let frame_wait_end = Instant::now();
        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown after frame wait");
            break;
        }
        if let Err(err) = xr_frame_stream.begin() {
            error!("Huawei OpenXR frame begin failed: {err}");
            break;
        }

        if !frame_state.should_render {
            if let Err(err) = xr_frame_stream.end(
                frame_state.predicted_display_time,
                xr::EnvironmentBlendMode::OPAQUE,
                &[],
            ) {
                error!("Huawei OpenXR empty frame end failed: {err}");
                break;
            }
            continue;
        }

        let display_time = crate::from_xr_time(frame_state.predicted_display_time);
        let predicted_period_nanos = frame_state.predicted_display_period.as_nanos();
        let frame_interval = if predicted_period_nanos > 0 {
            Duration::from_nanos(predicted_period_nanos as u64)
        } else {
            Duration::from_secs_f32(1.0 / HUAWEI_REFRESH_RATE_HZ)
        };

        let (flags, views) = xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                frame_state.predicted_display_time,
                &stage_space,
            )
            .unwrap();

        if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) && views.len() >= 2 {
            let current_views = [
                ViewParams {
                    pose: crate::from_xr_pose(views[0].pose),
                    fov: crate::from_xr_fov(views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(views[1].pose),
                    fov: crate::from_xr_fov(views[1].fov),
                },
            ];
            last_view_params = current_views;

            if stream_renderer.is_some() && !view_config_sent {
                core_ctx.send_view_params(orthogonal_views_preserving_fov(current_views));
                view_config_sent = true;
            }
        }

        if stream_renderer.is_some() {
            let int_ctx = interaction_context.read();
            let _ = xr_session.sync_actions(&[(&int_ctx.action_set).into()]);

            let mut buttons = interaction::update_buttons(&xr_session, &int_ctx.button_actions);
            input::normalize_thumbstick_entries(
                &mut buttons,
                &mut raw_left_stick,
                &mut raw_right_stick,
            );
            if !buttons.is_empty() {
                core_ctx.send_buttons(buttons);
            }

            let poll_time = input::estimate_render_poll_timestamp(
                crate::xr_runtime_now(&xr_instance).map(crate::from_xr_time),
                display_time,
                frame_interval,
                &mut last_poll_timestamp,
            );
            let target_time = poll_time + core_ctx.get_total_prediction_offset();
            let poll_xr_time = crate::to_xr_time(poll_time);

            let mut device_motions = Vec::with_capacity(3);
            if let Ok((head_loc, head_vel)) = view_space.relate(&stage_space, poll_xr_time)
                && head_loc
                    .location_flags
                    .contains(xr::SpaceLocationFlags::ORIENTATION_VALID)
            {
                let head_pose = crate::from_xr_pose(head_loc.pose);
                if input::is_valid_pose(head_pose) {
                    let runtime_linear = head_vel
                        .velocity_flags
                        .contains(xr::SpaceVelocityFlags::LINEAR_VALID)
                        .then(|| crate::from_xr_vec3(head_vel.linear_velocity));
                    let runtime_angular = head_vel
                        .velocity_flags
                        .contains(xr::SpaceVelocityFlags::ANGULAR_VALID)
                        .then(|| crate::from_xr_vec3(head_vel.angular_velocity));
                    let (fallback_linear, fallback_angular) =
                        head_velocity_estimator.update_head(poll_time, head_pose);
                    let (linear_velocity, angular_velocity) = input::sanitize_huawei_head_velocity(
                        runtime_linear,
                        runtime_angular,
                        fallback_linear,
                        fallback_angular,
                    );
                    device_motions.push((
                        *HEAD_ID,
                        alvr_common::DeviceMotion {
                            pose: head_pose,
                            linear_velocity,
                            angular_velocity,
                        },
                    ));
                } else {
                    head_velocity_estimator.reset();
                }
            } else {
                head_velocity_estimator.reset();
            }
            for (idx, device_id) in [(0, *HAND_LEFT_ID), (1, *HAND_RIGHT_ID)] {
                let hand = interaction::get_hand_data(
                    &xr_session,
                    Platform::HuaweiVrGlass,
                    &stage_space,
                    poll_time,
                    target_time,
                    &int_ctx.hands_interaction[idx],
                    &mut last_controller_poses[idx],
                    Some(&mut controller_velocity_estimators[idx]),
                    &mut last_palm_poses[idx],
                );
                if let Some(motion) = hand.grip_motion {
                    device_motions.push((device_id, motion));
                }
            }

            core_ctx.send_tracking(TrackingData {
                poll_timestamp: target_time,
                device_motions,
                hand_skeletons: [None, None],
                face: Default::default(),
                body: None,
            });
        }

        let frame_poll_deadline =
            compute_frame_poll_deadline(frame_wait_end, Instant::now(), frame_interval);
        let (frame_timestamp, hardware_buffer, frame_is_reused, should_report_frame) =
            if let Some(source) = &mut decoder_source
                && let Some(frame) = source.get_frame_until(frame_poll_deadline)
            {
                let should_report = frame_telemetry.should_report(frame.timestamp, frame.is_reused)
                    && !frame.buffer_ptr.is_null();
                (
                    frame.timestamp,
                    frame.buffer_ptr,
                    frame.is_reused,
                    should_report,
                )
            } else {
                (display_time, ptr::null_mut(), false, false)
            };

        let resolution = stream_config
            .as_ref()
            .map(|c| alvr_graphics::compute_target_view_resolution(c.view_resolution, &c.upscaling))
            .unwrap_or(default_view_resolution);

        let mut skipped_reused_frame = false;
        if let Some(renderer) = &stream_renderer {
            match swapchain_render_state.action_for_frame(frame_is_reused, hardware_buffer) {
                ReusedFrameAction::Render => {
                    render_stereo_stream(&mut swapchains, renderer, hardware_buffer);
                    swapchain_render_state.record_rendered_frame(hardware_buffer);
                }
                ReusedFrameAction::SkipAcquireAndRender => {
                    skipped_reused_frame = true;
                }
            }
        } else {
            for (eye, swapchain) in swapchains.iter_mut().enumerate() {
                swapchain.acquire_image().unwrap();
                swapchain.wait_image(xr::Duration::INFINITE).unwrap();
                lobby_renderer.render_view(eye);
                swapchain.release_image().unwrap();
            }
        }

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: resolution.x as i32,
                height: resolution.y as i32,
            },
        };
        let submit_frame =
            |xr_frame_stream: &mut xr::FrameStream<xr::OpenGlEs>,
             swapchains: &[xr::Swapchain<xr::OpenGlEs>; 2]| {
                let projection_views = [
                    xr::CompositionLayerProjectionView::new()
                        .pose(crate::to_xr_pose(last_view_params[0].pose))
                        .fov(crate::to_xr_fov(last_view_params[0].fov))
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(&swapchains[0])
                                .image_rect(rect),
                        ),
                    xr::CompositionLayerProjectionView::new()
                        .pose(crate::to_xr_pose(last_view_params[1].pose))
                        .fov(crate::to_xr_fov(last_view_params[1].fov))
                        .sub_image(
                            xr::SwapchainSubImage::new()
                                .swapchain(&swapchains[1])
                                .image_rect(rect),
                        ),
                ];
                let layer = xr::CompositionLayerProjection::new()
                    .space(&stage_space)
                    .views(&projection_views);

                xr_frame_stream.end(
                    frame_state.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &[&layer],
                )
            };

        if should_report_frame {
            core_ctx.report_compositor_start(frame_timestamp);
        }
        if let Err(err) = submit_frame(&mut xr_frame_stream, &swapchains) {
            if skipped_reused_frame && let Some(renderer) = &stream_renderer {
                warn!(
                    "Huawei OpenXR frame end failed after skipping reused frame ({err}); falling back to acquire/release on reused frames"
                );
                swapchain_render_state.disable_reused_frame_skip();
                render_stereo_stream(&mut swapchains, renderer, hardware_buffer);
                swapchain_render_state.record_rendered_frame(hardware_buffer);
                if let Err(retry_err) = submit_frame(&mut xr_frame_stream, &swapchains) {
                    error!("Huawei OpenXR frame end failed after fallback render: {retry_err}");
                    break;
                }
            } else {
                error!("Huawei OpenXR frame end failed: {err}");
                break;
            }
        }
        if should_report_frame {
            let vsync_queue = compute_vsync_queue(
                crate::xr_runtime_now(&xr_instance),
                display_time,
                frame_interval,
                frame_wait_end,
                Instant::now(),
            );
            core_ctx.report_submit(frame_timestamp, vsync_queue);
        }
    }

    if session_running {
        core_ctx.pause();
        let _ = xr_session.end();
    }
}
