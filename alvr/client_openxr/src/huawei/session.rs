use super::{
    FrameTimingSnapshot, HUAWEI_REFRESH_RATE_HZ, activity, clamp_openxr_display_time,
    compute_frame_poll_deadline, compute_tracking_poll_interval, diag_log,
    estimate_input_thread_poll_timestamp, input, orthogonal_views_preserving_fov,
    retain_video_frame_metadata, runtime,
};
use crate::{
    interaction::{self, InteractionContext, InteractionSourcesConfig},
    stream::{FrameTelemetryState, ParsedStreamConfig, compute_vsync_queue},
};
use alvr_client_core::{
    ClientCapabilities, ClientCoreContext, ClientCoreEvent, VideoFrameMetadata,
    video_decoder::{self, VideoDecoderConfig, VideoDecoderSource},
};
use alvr_common::{
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, RelaxedAtomic, ViewParams, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::{Mutex, RwLock},
    warn,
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
    thread::{self, JoinHandle},
    time::{Duration, Instant},
};

const GL_RGBA8: u32 = 0x8058;

#[derive(Default)]
struct HuaweiTrackingState {
    last_controller_poses: [Pose; 2],
    controller_velocity_estimators: [input::HuaweiVelocityEstimator; 2],
    head_velocity_estimator: input::HuaweiVelocityEstimator,
    last_poll_timestamp: Option<Duration>,
    last_palm_poses: [Pose; 2],
}

impl HuaweiTrackingState {
    fn reset(&mut self) {
        self.head_velocity_estimator.reset();
        self.controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
        self.last_poll_timestamp = None;
    }

    fn poll_once(
        &mut self,
        core_ctx: &ClientCoreContext,
        xr_session: &xr::Session<xr::OpenGlEs>,
        interaction_context: &RwLock<InteractionContext>,
        view_space: &xr::Space,
        stage_space: &xr::Space,
        poll_time: Duration,
    ) -> Result<(), xr::sys::Result> {
        let int_ctx = interaction_context.read();
        xr_session.sync_actions(&[(&int_ctx.action_set).into()])?;

        let buttons = interaction::update_buttons(
            xr_session,
            Platform::HuaweiVrGlass,
            &int_ctx.button_actions,
        );
        if !buttons.is_empty() {
            core_ctx.send_buttons(buttons);
        }

        let target_time = poll_time + core_ctx.get_total_prediction_offset();
        let poll_xr_time = crate::to_xr_time(poll_time);

        let mut device_motions = Vec::with_capacity(3);
        if let Ok((head_loc, head_vel)) = view_space.relate(stage_space, poll_xr_time)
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
                let (fallback_linear, fallback_angular) = self
                    .head_velocity_estimator
                    .update_head(poll_time, head_pose);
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
                self.head_velocity_estimator.reset();
            }
        } else {
            self.head_velocity_estimator.reset();
        }

        for (idx, device_id) in [(0, *HAND_LEFT_ID), (1, *HAND_RIGHT_ID)] {
            let hand = interaction::get_hand_data(
                xr_session,
                Platform::HuaweiVrGlass,
                stage_space,
                poll_time,
                target_time,
                &int_ctx.hands_interaction[idx],
                &mut self.last_controller_poses[idx],
                Some(&mut self.controller_velocity_estimators[idx]),
                &mut self.last_palm_poses[idx],
            );
            if let Some(motion) = hand.grip_motion {
                device_motions.push((device_id, motion));
            }
        }

        drop(int_ctx);

        core_ctx.send_tracking(TrackingData {
            poll_timestamp: target_time,
            device_motions,
            hand_skeletons: [None, None],
            face: Default::default(),
            body: None,
        });

        Ok(())
    }
}

struct HuaweiInputThread {
    handle: Option<JoinHandle<()>>,
    running: Arc<RelaxedAtomic>,
    fallback: Arc<RelaxedAtomic>,
}

impl HuaweiInputThread {
    fn new() -> Self {
        Self {
            handle: None,
            running: Arc::new(RelaxedAtomic::new(false)),
            fallback: Arc::new(RelaxedAtomic::new(false)),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn start(
        &mut self,
        core_ctx: Arc<ClientCoreContext>,
        xr_session: xr::Session<xr::OpenGlEs>,
        interaction_context: Arc<RwLock<InteractionContext>>,
        view_space: Arc<xr::Space>,
        stage_space: Arc<xr::Space>,
        frame_timing: Arc<Mutex<Option<FrameTimingSnapshot>>>,
        refresh_rate_hz: f32,
    ) {
        self.stop();
        self.fallback.set(false);
        self.running.set(true);

        let running = Arc::clone(&self.running);
        let fallback = Arc::clone(&self.fallback);
        self.handle = Some(thread::spawn(move || {
            huawei_input_loop(
                &core_ctx,
                xr_session,
                &interaction_context,
                &view_space,
                &stage_space,
                &frame_timing,
                refresh_rate_hz,
                running,
                fallback,
            );
        }));
    }

    fn stop(&mut self) {
        self.running.set(false);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }

    fn is_fallback(&self) -> bool {
        self.fallback.value()
    }

    fn is_running(&self) -> bool {
        self.handle.is_some() && self.running.value()
    }
}

impl Drop for HuaweiInputThread {
    fn drop(&mut self) {
        self.stop();
    }
}

#[allow(clippy::too_many_arguments)]
fn huawei_input_loop(
    core_ctx: &ClientCoreContext,
    xr_session: xr::Session<xr::OpenGlEs>,
    interaction_context: &RwLock<InteractionContext>,
    view_space: &xr::Space,
    stage_space: &xr::Space,
    frame_timing: &Mutex<Option<FrameTimingSnapshot>>,
    refresh_rate_hz: f32,
    running: Arc<RelaxedAtomic>,
    fallback: Arc<RelaxedAtomic>,
) {
    let mut tracking_state = HuaweiTrackingState::default();
    let poll_interval = compute_tracking_poll_interval(refresh_rate_hz);
    let mut deadline = Instant::now();

    while running.value() && !activity::is_exit_requested() {
        let now = Instant::now();
        let runtime_now = crate::xr_runtime_now(xr_session.instance()).map(crate::from_xr_time);
        let snapshot = *frame_timing.lock();

        if let Some(poll_time) = estimate_input_thread_poll_timestamp(
            runtime_now,
            snapshot,
            now,
            &mut tracking_state.last_poll_timestamp,
        ) && let Err(err) = tracking_state.poll_once(
            core_ctx,
            &xr_session,
            interaction_context,
            view_space,
            stage_space,
            poll_time,
        ) {
            error!(
                "Huawei input thread sync_actions failed ({err:?}); falling back to pre-wait render-thread polling"
            );
            diag_log(&format!(
                "Huawei input thread sync_actions failed ({err:?}); falling back to render-thread polling"
            ));
            fallback.set(true);
            running.set(false);
            break;
        }

        if !running.value() || activity::is_exit_requested() {
            break;
        }

        deadline += poll_interval;
        let sleep_now = Instant::now();
        if deadline < sleep_now {
            deadline = sleep_now;
        }
        thread::sleep(deadline.saturating_duration_since(sleep_now));
    }
}

fn check_xr_result(res: xr::sys::Result) -> xr::Result<()> {
    if res.into_raw() >= 0 {
        Ok(())
    } else {
        Err(res)
    }
}

/// Huawei HVRSDK 3.5 (OpenXR 1.0.3) rejects `NULL` info structs with `XR_ERROR_VALIDATION_FAILURE`,
/// whereas `openxr` 0.21 passes `ptr::null()` for `xrWaitFrame`, `xrBeginFrame`,
/// `xrAcquireSwapchainImage`, and `xrReleaseSwapchainImage`. Pass explicit typed info structs.
fn huawei_wait_frame(xr_session: &xr::Session<xr::OpenGlEs>) -> xr::Result<xr::FrameState> {
    let wait_info = xr::sys::FrameWaitInfo {
        ty: xr::sys::FrameWaitInfo::TYPE,
        next: ptr::null(),
    };
    let mut frame_state = xr::sys::FrameState::out(ptr::null_mut());
    let out = unsafe {
        check_xr_result((xr_session.instance().fp().wait_frame)(
            xr_session.as_raw(),
            &wait_info,
            frame_state.as_mut_ptr(),
        ))?;
        frame_state.assume_init()
    };
    Ok(xr::FrameState {
        predicted_display_time: out.predicted_display_time,
        predicted_display_period: out.predicted_display_period,
        should_render: out.should_render.into(),
    })
}

fn huawei_begin_frame(xr_session: &xr::Session<xr::OpenGlEs>) -> xr::Result<()> {
    let begin_info = xr::sys::FrameBeginInfo {
        ty: xr::sys::FrameBeginInfo::TYPE,
        next: ptr::null(),
    };
    unsafe {
        check_xr_result((xr_session.instance().fp().begin_frame)(
            xr_session.as_raw(),
            &begin_info,
        ))
    }
}

fn huawei_acquire_swapchain_image(
    xr_session: &xr::Session<xr::OpenGlEs>,
    swapchain: &xr::Swapchain<xr::OpenGlEs>,
) -> xr::Result<u32> {
    let acquire_info = xr::sys::SwapchainImageAcquireInfo {
        ty: xr::sys::SwapchainImageAcquireInfo::TYPE,
        next: ptr::null(),
    };
    let mut index = 0;
    unsafe {
        check_xr_result((xr_session.instance().fp().acquire_swapchain_image)(
            swapchain.as_raw(),
            &acquire_info,
            &mut index,
        ))?;
    }
    Ok(index)
}

fn huawei_wait_swapchain_image(
    xr_session: &xr::Session<xr::OpenGlEs>,
    swapchain: &xr::Swapchain<xr::OpenGlEs>,
    timeout: xr::Duration,
) -> xr::Result<()> {
    let wait_info = xr::sys::SwapchainImageWaitInfo {
        ty: xr::sys::SwapchainImageWaitInfo::TYPE,
        next: ptr::null(),
        timeout,
    };
    unsafe {
        check_xr_result((xr_session.instance().fp().wait_swapchain_image)(
            swapchain.as_raw(),
            &wait_info,
        ))
    }
}

fn huawei_release_swapchain_image(
    xr_session: &xr::Session<xr::OpenGlEs>,
    swapchain: &xr::Swapchain<xr::OpenGlEs>,
) -> xr::Result<()> {
    let release_info = xr::sys::SwapchainImageReleaseInfo {
        ty: xr::sys::SwapchainImageReleaseInfo::TYPE,
        next: ptr::null(),
    };
    unsafe {
        check_xr_result((xr_session.instance().fp().release_swapchain_image)(
            swapchain.as_raw(),
            &release_info,
        ))
    }
}

fn create_swapchain_pair(
    xr_session: &xr::Session<xr::OpenGlEs>,
    resolution: UVec2,
    format: u32,
) -> Result<[xr::Swapchain<xr::OpenGlEs>; 2], String> {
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
    let left = xr_session
        .create_swapchain(&info)
        .map_err(|err| format!("create left swapchain failed: {err}"))?;
    let _ = left
        .enumerate_images()
        .map_err(|err| format!("enumerate left swapchain images failed: {err}"))?;
    let right = xr_session
        .create_swapchain(&info)
        .map_err(|err| format!("create right swapchain failed: {err}"))?;
    let _ = right
        .enumerate_images()
        .map_err(|err| format!("enumerate right swapchain images failed: {err}"))?;

    Ok([left, right])
}

/// Self-contained OpenXR session loop for Huawei VR Glass using `alvr_huawei_graphics` directly.
pub fn run(native_window: *mut c_void) {
    alvr_client_core::init_logging();
    diag_log("huawei::session::run entered");

    if let Err(err) = run_inner(native_window) {
        error!("Huawei OpenXR session exited with error: {err}");
        diag_log(&format!("huawei::session error: {err}"));
    } else {
        diag_log("huawei::session::run exited cleanly");
    }
}

fn run_inner(native_window: *mut c_void) -> Result<(), String> {
    let xr_entry = runtime::load_openxr_entry()
        .map_err(|err| format!("Failed to load Huawei OpenXR loader: {err}"))?;
    diag_log("OpenXR loader loaded");

    if let Err(err) = xr_entry.enumerate_layers() {
        warn!("Failed to enumerate Huawei OpenXR API layers: {err}");
    }

    let available_exts = xr_entry
        .enumerate_extensions()
        .map_err(|err| format!("Failed to enumerate Huawei OpenXR extensions: {err}"))?;
    diag_log(&format!(
        "OpenXR extensions: gles={}, android_create={}, timespec={}, perf={}",
        available_exts.khr_opengl_es_enable,
        available_exts.khr_android_create_instance,
        available_exts.khr_convert_timespec_time,
        available_exts.ext_performance_settings,
    ));

    let mut exts = xr::ExtensionSet::default();
    exts.ext_performance_settings = available_exts.ext_performance_settings;
    // Unconditionally enable XR_KHR_android_create_instance so `openxr` passes
    // XrInstanceCreateInfoAndroidKHR (applicationVM + applicationActivity) to Huawei HVRSDK 3.5.
    exts.khr_android_create_instance = true;
    exts.khr_convert_timespec_time = available_exts.khr_convert_timespec_time;
    exts.khr_opengl_es_enable = true;

    if activity::is_exit_requested() {
        info!("Huawei Activity requested OpenXR shutdown before instance creation");
        return Ok(());
    }

    let xr_instance = xr_entry
        .create_instance(&runtime::application_info(), &exts, &[])
        .map_err(|err| format!("Failed to create Huawei OpenXR instance: {err}"))?;
    diag_log("OpenXR instance created");

    // Match Huawei's official HVRSDK 3.5 demo pre-session queries before EGL initialization.
    if let Ok(props) = xr_instance.properties() {
        info!("Huawei OpenXR instance properties: {props:?}");
    }

    let xr_system = xr_instance
        .system(xr::FormFactor::HEAD_MOUNTED_DISPLAY)
        .map_err(|err| format!("xrGetSystem failed: {err}"))?;
    let _ = xr_instance.system_properties(xr_system);
    let _ = xr_instance.enumerate_view_configurations(xr_system);
    let _ = xr_instance
        .view_configuration_properties(xr_system, xr::ViewConfigurationType::PRIMARY_STEREO);
    let views_config = xr_instance
        .enumerate_view_configuration_views(xr_system, xr::ViewConfigurationType::PRIMARY_STEREO)
        .map_err(|err| format!("enumerate_view_configuration_views failed: {err}"))?;
    if views_config.is_empty() {
        return Err("Huawei OpenXR returned 0 primary stereo views".to_owned());
    }
    let _ = xr_instance
        .enumerate_environment_blend_modes(xr_system, xr::ViewConfigurationType::PRIMARY_STEREO);

    // Mandatory call before EGL initialization on Huawei HVRSDK 3.5.x.
    let _ = xr_instance
        .graphics_requirements::<xr::OpenGlEs>(xr_system)
        .map_err(|err| format!("graphics_requirements failed: {err}"))?;

    let default_view_resolution = UVec2::new(
        views_config[0].recommended_image_rect_width,
        views_config[0].recommended_image_rect_height,
    );
    let max_view_resolution = UVec2::new(
        views_config[0].max_image_rect_width,
        views_config[0].max_image_rect_height,
    );
    diag_log(&format!(
        "pre-session ready: view={}x{}, max={}x{}",
        default_view_resolution.x,
        default_view_resolution.y,
        max_view_resolution.x,
        max_view_resolution.y,
    ));

    let egl_context = Rc::new(HuaweiEglContext::new(native_window));
    egl_context.make_current();
    diag_log("Huawei EGL context created and current");

    let session_create_info = xr::opengles::SessionCreateInfo::Android {
        display: egl_context.display.as_ptr(),
        config: egl_context.config.as_ptr(),
        context: egl_context.context.as_ptr(),
    };

    let (xr_session, _xr_frame_waiter, mut xr_frame_stream) = unsafe {
        xr_instance
            .create_session(xr_system, &session_create_info)
            .map_err(|err| format!("xrCreateSession failed: {err}"))?
    };
    diag_log("xrCreateSession succeeded");

    // HVRSDK 3.5 expects swapchain format enumeration and swapchain creation right after session
    // creation while the EGL context is current.
    egl_context.make_current();
    let formats = xr_session
        .enumerate_swapchain_formats()
        .map_err(|err| format!("enumerate_swapchain_formats failed: {err}"))?;
    diag_log(&format!("swapchain formats: {formats:?}"));
    let mut lobby_swapchains =
        create_swapchain_pair(&xr_session, default_view_resolution, GL_RGBA8)?;
    egl_context.make_current();
    diag_log("lobby swapchains created");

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
    diag_log("ClientCoreContext ready");

    let interaction_context = Arc::new(RwLock::new(InteractionContext::new(
        xr_session.clone(),
        vec![],
        xr_system,
        Platform::HuaweiVrGlass,
    )));
    diag_log("InteractionContext ready");

    let _ = xr_session.enumerate_reference_spaces();
    let view_space = Arc::new(
        xr_session
            .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
            .map_err(|err| format!("create VIEW reference space failed: {err}"))?,
    );
    let (stage_space_type, stage_space) = match xr_session
        .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
    {
        Ok(space) => (xr::ReferenceSpaceType::STAGE, Arc::new(space)),
        Err(err) => {
            warn!("STAGE reference space unavailable on Huawei runtime ({err}); using LOCAL");
            let local_space = xr_session
                .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
                .map_err(|local_err| format!("create LOCAL reference space failed: {local_err}"))?;
            (xr::ReferenceSpaceType::LOCAL, Arc::new(local_space))
        }
    };
    diag_log(&format!(
        "reference spaces ready: stage={stage_space_type:?}"
    ));

    let lobby_renderer = HuaweiFramebufferRenderer::new(
        Rc::clone(&egl_context),
        default_view_resolution,
        "正在搜索电脑串流端…",
    );

    let default_xr_view = crate::default_view();
    let default_view_param = ViewParams {
        pose: crate::from_xr_pose(default_xr_view.pose),
        fov: crate::from_xr_fov(default_xr_view.fov),
    };

    let mut stream_swapchains: Option<[xr::Swapchain<xr::OpenGlEs>; 2]> = None;
    let mut stream_renderer: Option<HuaweiStreamRenderer> = None;
    let mut decoder: Option<(VideoDecoderConfig, VideoDecoderSource)> = None;
    let mut stream_config: Option<ParsedStreamConfig> = None;
    let mut session_running = false;
    let mut event_storage = xr::EventDataBuffer::new();
    let mut last_view_params = [default_view_param; 2];
    let mut last_good_video_frame_metadata = VideoFrameMetadata {
        view_params: [default_view_param; 2],
        foveation_center_shifts: None,
    };
    let mut frame_telemetry = FrameTelemetryState::default();
    let mut view_config_sent = false;
    let frame_timing = Arc::new(Mutex::new(None::<FrameTimingSnapshot>));
    let mut input_thread = HuaweiInputThread::new();
    let mut fallback_tracking_state = HuaweiTrackingState::default();
    let mut logged_first_lobby_frame = false;
    let mut logged_first_stream_frame = false;
    let mut logged_first_decoded_frame = false;

    'render_loop: loop {
        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown");
            break 'render_loop;
        }

        while let Some(event) = xr_instance
            .poll_event(&mut event_storage)
            .map_err(|err| format!("poll_event failed: {err}"))?
        {
            match event {
                xr::Event::SessionStateChanged(event) => match event.state() {
                    xr::SessionState::READY => {
                        xr_session
                            .begin(xr::ViewConfigurationType::PRIMARY_STEREO)
                            .map_err(|err| format!("xrBeginSession failed: {err}"))?;
                        session_running = true;
                        core_ctx.resume();
                        if let Some(cfg) = &stream_config
                            && !input_thread.is_running()
                            && !input_thread.is_fallback()
                        {
                            input_thread.start(
                                Arc::clone(&core_ctx),
                                xr_session.clone(),
                                Arc::clone(&interaction_context),
                                Arc::clone(&view_space),
                                Arc::clone(&stage_space),
                                Arc::clone(&frame_timing),
                                cfg.refresh_rate_hint,
                            );
                        }
                        diag_log("SessionState::READY -> session started");
                    }
                    xr::SessionState::STOPPING => {
                        input_thread.stop();
                        session_running = false;
                        core_ctx.pause();
                        let _ = xr_session.end();
                        diag_log("SessionState::STOPPING -> session ended");
                    }
                    xr::SessionState::EXITING | xr::SessionState::LOSS_PENDING => {
                        diag_log(&format!("SessionState::{:?} -> exiting", event.state()));
                        break 'render_loop;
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
                xr::Event::InstanceLossPending(_) => {
                    diag_log("InstanceLossPending -> exiting");
                    break 'render_loop;
                }
                _ => (),
            }
        }

        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown");
            break 'render_loop;
        }

        while let Some(event) = core_ctx.poll_event() {
            match event {
                ClientCoreEvent::UpdateHudMessage(message) => {
                    lobby_renderer.update_hud_message(&message);
                }
                ClientCoreEvent::StreamingStarted(config) => {
                    input_thread.stop();
                    let parsed = ParsedStreamConfig::new(&config);
                    let resolution = alvr_graphics::compute_target_view_resolution(
                        parsed.view_resolution,
                        &parsed.upscaling,
                    );
                    diag_log(&format!(
                        "StreamingStarted: view={}x{}, target={}x{}, ffe={}",
                        parsed.view_resolution.x,
                        parsed.view_resolution.y,
                        resolution.x,
                        resolution.y,
                        parsed.foveated_encoding_config.is_some(),
                    ));
                    // Keep lobby swapchains alive (matching v0.5.0) so HxrSwapchain::~HxrSwapchain
                    // is never called while initializing the streaming swapchains.
                    let _ = xr_session.enumerate_swapchain_formats();
                    stream_swapchains =
                        Some(create_swapchain_pair(&xr_session, resolution, GL_RGBA8)?);
                    stream_renderer = Some(HuaweiStreamRenderer::new(
                        Rc::clone(&egl_context),
                        parsed.view_resolution,
                        resolution,
                        parsed.foveated_encoding_config,
                        !parsed.enable_hdr,
                    ));
                    {
                        let mut int_ctx = interaction_context.write();
                        int_ctx.select_sources(&InteractionSourcesConfig::new(&config));
                        core_ctx.send_active_interaction_profile(
                            *HAND_LEFT_ID,
                            int_ctx.hands_interaction[0].controllers_profile_id,
                            int_ctx.hands_interaction[0].input_ids.clone(),
                        );
                        core_ctx.send_active_interaction_profile(
                            *HAND_RIGHT_ID,
                            int_ctx.hands_interaction[1].controllers_profile_id,
                            int_ctx.hands_interaction[1].input_ids.clone(),
                        );
                    }
                    if let Ok(bounds) = xr_session.reference_space_bounds_rect(stage_space_type) {
                        core_ctx.send_playspace(bounds.map(|b| Vec2::new(b.width, b.height)));
                    }
                    core_ctx.send_proximity_state(true);
                    let refresh_rate_hint = parsed.refresh_rate_hint;
                    stream_config = Some(parsed);
                    view_config_sent = false;
                    last_good_video_frame_metadata = VideoFrameMetadata {
                        view_params: last_view_params,
                        foveation_center_shifts: None,
                    };
                    logged_first_stream_frame = false;
                    logged_first_decoded_frame = false;
                    fallback_tracking_state.reset();
                    frame_telemetry.reset();
                    if session_running {
                        input_thread.start(
                            Arc::clone(&core_ctx),
                            xr_session.clone(),
                            Arc::clone(&interaction_context),
                            Arc::clone(&view_space),
                            Arc::clone(&stage_space),
                            Arc::clone(&frame_timing),
                            refresh_rate_hint,
                        );
                    }
                }
                ClientCoreEvent::StreamingStopped => {
                    input_thread.stop();
                    diag_log("StreamingStopped -> returning to lobby");
                    stream_renderer = None;
                    decoder = None;
                    stream_swapchains = None;
                    stream_config = None;
                    last_good_video_frame_metadata = VideoFrameMetadata {
                        view_params: [default_view_param; 2],
                        foveation_center_shifts: None,
                    };
                    fallback_tracking_state.reset();
                    frame_telemetry.reset();
                }
                ClientCoreEvent::Haptics {
                    device_id,
                    duration,
                    frequency,
                    amplitude,
                } => {
                    let int_ctx = interaction_context.read();
                    let hand_idx = usize::from(device_id != *HAND_LEFT_ID);
                    let hand = &int_ctx.hands_interaction[hand_idx];
                    if let Err(err) = hand.vibration_action.apply_feedback(
                        &xr_session,
                        hand.subaction_path,
                        &xr::HapticVibration::new()
                            .amplitude(amplitude.clamp(0.0, 1.0))
                            .frequency(frequency.max(0.0))
                            .duration(xr::Duration::from_nanos(duration.as_nanos() as i64)),
                    ) {
                        error!("Failed to apply Huawei haptic feedback: {err}");
                    }
                }
                ClientCoreEvent::DecoderConfig { codec, config_nal } => {
                    if let Some(cfg) = &stream_config {
                        let encoded_view_resolution = cfg
                            .foveated_encoding_config
                            .map(|ffe| UVec2::from_array(ffe.encoded_view_resolution))
                            .unwrap_or(cfg.view_resolution);
                        let configured_frame_size = Some((
                            encoded_view_resolution.x.saturating_mul(2),
                            encoded_view_resolution.y,
                        ));
                        let new_config = VideoDecoderConfig {
                            codec,
                            force_software_decoder: cfg.force_software_decoder,
                            max_buffering_frames: cfg.max_buffering_frames,
                            buffering_history_weight: cfg.buffering_history_weight,
                            configured_frame_size,
                            options: cfg.decoder_options.clone(),
                            config_buffer: config_nal,
                        };

                        // Ignore duplicate DecoderConfig packets sent on subsequent keyframes;
                        // recreating MediaCodec here stalls the render thread and triggers an
                        // infinite RequestIdr -> DecoderConfig -> disconnect loop.
                        let should_recreate = match &decoder {
                            Some((existing, _)) => *existing != new_config,
                            None => true,
                        };
                        if !should_recreate {
                            continue;
                        }

                        diag_log(&format!(
                            "DecoderConfig: codec={codec:?}, nal_len={}, size={configured_frame_size:?}",
                            new_config.config_buffer.len(),
                        ));
                        if let Some(renderer) = &stream_renderer {
                            renderer.clear_hardware_buffer_cache();
                        }
                        drop(decoder.take());
                        frame_telemetry.reset();

                        match video_decoder::create_decoder(new_config.clone(), {
                            let core_ctx = Arc::clone(&core_ctx);
                            move |res| match res {
                                Ok(ts) => core_ctx.report_frame_decoded(ts),
                                Err(err) => {
                                    diag_log(&format!("Video decoder fatal error: {err}"));
                                    core_ctx.report_fatal_decoder_error(&err.to_string())
                                }
                            }
                        }) {
                            Ok((mut sink, source)) => {
                                decoder = Some((new_config, source));
                                core_ctx.set_decoder_input_callback(Box::new(
                                    move |timestamp, buffer| -> bool {
                                        sink.push_nal(timestamp, buffer)
                                    },
                                ));
                                diag_log("Video decoder created");
                            }
                            Err(err) => {
                                decoder = None;
                                diag_log(&format!("Video decoder init failed: {err:#}"));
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

        let frame_state = match huawei_wait_frame(&xr_session) {
            Ok(state) => state,
            Err(err) => {
                error!("Huawei OpenXR frame wait failed: {err}");
                diag_log(&format!("xrWaitFrame failed: {err}"));
                break 'render_loop;
            }
        };
        let frame_wait_end = Instant::now();
        if activity::is_exit_requested() {
            info!("Huawei Activity requested OpenXR shutdown after frame wait");
            break 'render_loop;
        }
        if let Err(err) = huawei_begin_frame(&xr_session) {
            error!("Huawei OpenXR frame begin failed: {err}");
            diag_log(&format!("xrBeginFrame failed: {err}"));
            break 'render_loop;
        }

        if !frame_state.should_render {
            // Do NOT call egl_context.make_current() here: Huawei's compositor owns the EGL
            // context between xrReleaseSwapchainImage and xrEndFrame (reclaiming fails with EGL_BAD_ACCESS).
            if let Err(err) = xr_frame_stream.end(
                frame_state.predicted_display_time,
                xr::EnvironmentBlendMode::OPAQUE,
                &[],
            ) {
                error!("Huawei OpenXR empty frame end failed: {err}");
                diag_log(&format!("empty xrEndFrame failed: {err}"));
                break 'render_loop;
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
        *frame_timing.lock() = Some(FrameTimingSnapshot {
            display_time,
            frame_interval,
            frame_wait_end,
        });

        let (flags, views) = xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                frame_state.predicted_display_time,
                &stage_space,
            )
            .map_err(|err| format!("locate_views failed: {err}"))?;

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
                let centered_views = orthogonal_views_preserving_fov(current_views);
                core_ctx.send_view_params(centered_views);
                view_config_sent = true;
                diag_log(&format!(
                    "LocalViewParams sent: raw_v0={:?}, sent_l={:?}, sent_r={:?}",
                    current_views[0].pose.position,
                    centered_views[0].pose.position,
                    centered_views[1].pose.position,
                ));
            }
        }

        // If the dedicated input thread encountered a runtime thread-affinity error on HVRSDK 3.5.x,
        // fall back cleanly to pre-wait single-thread polling so tracking does not block behind decode.
        if stream_renderer.is_some() && input_thread.is_fallback() {
            let poll_time = input::estimate_render_poll_timestamp(
                crate::xr_runtime_now(&xr_instance).map(crate::from_xr_time),
                display_time,
                frame_interval,
                &mut fallback_tracking_state.last_poll_timestamp,
            );
            if let Err(err) = fallback_tracking_state.poll_once(
                &core_ctx,
                &xr_session,
                &interaction_context,
                &view_space,
                &stage_space,
                poll_time,
            ) {
                error!("Huawei render-thread fallback sync_actions failed: {err:?}");
            }
        }

        let (
            frame_timestamp,
            hardware_buffer,
            projection_view_params,
            submit_display_time,
            should_report_submit,
        ) = if stream_renderer.is_some() {
            let frame_poll_deadline = compute_frame_poll_deadline(frame_wait_end, frame_interval);
            let frame_result = if let Some((_, source)) = &mut decoder {
                source.get_frame_until(frame_poll_deadline)
            } else {
                None
            };

            let (timestamp, frame_metadata, buffer_ptr, should_report) = if let Some(frame) =
                frame_result
            {
                let is_new_frame = frame_telemetry.should_report(frame.timestamp, frame.is_reused);
                let maybe_metadata = if is_new_frame {
                    core_ctx.report_compositor_start(frame.timestamp)
                } else {
                    core_ctx.video_frame_metadata_for_timestamp(frame.timestamp)
                };
                let metadata = retain_video_frame_metadata(
                    &mut last_good_video_frame_metadata,
                    maybe_metadata,
                );

                (
                    frame.timestamp,
                    metadata,
                    frame.buffer_ptr,
                    is_new_frame && !frame.buffer_ptr.is_null(),
                )
            } else {
                (
                    display_time,
                    last_good_video_frame_metadata,
                    ptr::null_mut(),
                    false,
                )
            };

            let openxr_display_time = if !buffer_ptr.is_null() {
                crate::to_xr_time(clamp_openxr_display_time(timestamp, display_time))
            } else {
                frame_state.predicted_display_time
            };
            (
                timestamp,
                buffer_ptr,
                frame_metadata.view_params,
                openxr_display_time,
                should_report,
            )
        } else {
            (
                display_time,
                ptr::null_mut(),
                last_view_params,
                frame_state.predicted_display_time,
                false,
            )
        };

        let active_swapchains = stream_swapchains.as_mut().unwrap_or(&mut lobby_swapchains);
        let resolution = stream_config
            .as_ref()
            .map(|c| alvr_graphics::compute_target_view_resolution(c.view_resolution, &c.upscaling))
            .unwrap_or(default_view_resolution);

        for (eye, swapchain) in active_swapchains.iter_mut().enumerate() {
            huawei_acquire_swapchain_image(&xr_session, swapchain)
                .map_err(|err| format!("acquire_image eye {eye} failed: {err}"))?;
            huawei_wait_swapchain_image(&xr_session, swapchain, xr::Duration::INFINITE)
                .map_err(|err| format!("wait_image eye {eye} failed: {err}"))?;
            if let Some(renderer) = &stream_renderer {
                unsafe { renderer.render_view(hardware_buffer, eye) };
            } else {
                lobby_renderer.render_view(eye);
            }
            huawei_release_swapchain_image(&xr_session, swapchain)
                .map_err(|err| format!("release_image eye {eye} failed: {err}"))?;
        }

        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: resolution.x as i32,
                height: resolution.y as i32,
            },
        };
        let projection_views = [
            xr::CompositionLayerProjectionView::new()
                .pose(crate::to_xr_pose(projection_view_params[0].pose))
                .fov(crate::to_xr_fov(projection_view_params[0].fov))
                .sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(&active_swapchains[0])
                        .image_array_index(0)
                        .image_rect(rect),
                ),
            xr::CompositionLayerProjectionView::new()
                .pose(crate::to_xr_pose(projection_view_params[1].pose))
                .fov(crate::to_xr_fov(projection_view_params[1].fov))
                .sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(&active_swapchains[1])
                        .image_array_index(0)
                        .image_rect(rect),
                ),
        ];
        let layer_flags = if stream_renderer.is_some() {
            xr::CompositionLayerFlags::EMPTY
        } else {
            xr::CompositionLayerFlags::BLEND_TEXTURE_SOURCE_ALPHA
        };
        let layer = xr::CompositionLayerProjection::new()
            .layer_flags(layer_flags)
            .space(&stage_space)
            .views(&projection_views);

        // Huawei's legacy runtime moves the application EGL context to its compositor after
        // releasing the acquired images. Call xrEndFrame directly without reclaiming EGL.
        if let Err(err) = xr_frame_stream.end(
            submit_display_time,
            xr::EnvironmentBlendMode::OPAQUE,
            &[&layer],
        ) {
            error!("Huawei OpenXR frame end failed: {err}");
            diag_log(&format!("xrEndFrame failed: {err}"));
            break 'render_loop;
        }
        if stream_renderer.is_some() {
            if !logged_first_stream_frame {
                diag_log(&format!(
                    "first stream frame submitted (decoded={})",
                    !hardware_buffer.is_null()
                ));
                logged_first_stream_frame = true;
            }
            if !hardware_buffer.is_null() && !logged_first_decoded_frame {
                diag_log("first decoded video frame presented!");
                logged_first_decoded_frame = true;
            }
        } else if !logged_first_lobby_frame {
            diag_log("first lobby frame submitted");
            logged_first_lobby_frame = true;
        }
        if should_report_submit {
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

    input_thread.stop();
    if session_running {
        core_ctx.pause();
        let _ = xr_session.end();
    }

    Ok(())
}
