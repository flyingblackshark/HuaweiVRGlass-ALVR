use super::{
    HUAWEI_REFRESH_RATE_HZ, activity, diag_log, input, orthogonal_views_preserving_fov, runtime,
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
    HAND_LEFT_ID, HAND_RIGHT_ID, HEAD_ID, Pose, ViewParams, error,
    glam::{UVec2, Vec2},
    info,
    parking_lot::RwLock,
    warn,
};
use alvr_huawei_graphics::{
    HUAWEI_LOBBY_TEXTURE_SIDE, HuaweiEglContext, HuaweiFramebufferRenderer, HuaweiStreamRenderer,
};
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LobbySwapchainMode {
    StaticImage,
    PerFrame,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum LobbyFrameAction {
    ReuseExisting,
    RenderCurrentSwapchains,
    RecreateAndRender,
}

#[derive(Debug)]
struct HuaweiLobbyState {
    mode: LobbySwapchainMode,
    dirty: bool,
    static_populated: bool,
}

impl HuaweiLobbyState {
    fn new(mode: LobbySwapchainMode) -> Self {
        Self {
            mode,
            dirty: true,
            static_populated: false,
        }
    }

    fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    fn on_swapchains_created(&mut self, mode: LobbySwapchainMode) {
        self.mode = mode;
        self.dirty = true;
        self.static_populated = false;
    }

    fn frame_action(&self) -> LobbyFrameAction {
        match self.mode {
            LobbySwapchainMode::PerFrame => LobbyFrameAction::RenderCurrentSwapchains,
            LobbySwapchainMode::StaticImage => {
                if !self.dirty && self.static_populated {
                    LobbyFrameAction::ReuseExisting
                } else if self.static_populated {
                    LobbyFrameAction::RecreateAndRender
                } else {
                    LobbyFrameAction::RenderCurrentSwapchains
                }
            }
        }
    }

    fn mark_rendered(&mut self) {
        self.dirty = false;
        if self.mode == LobbySwapchainMode::StaticImage {
            self.static_populated = true;
        }
    }

    fn fallback_to_per_frame(&mut self) {
        self.mode = LobbySwapchainMode::PerFrame;
        self.dirty = true;
        self.static_populated = false;
    }

    fn prefers_static_swapchain(&self) -> bool {
        self.mode == LobbySwapchainMode::StaticImage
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
    create_flags: xr::SwapchainCreateFlags,
) -> Result<[xr::Swapchain<xr::OpenGlEs>; 2], String> {
    let info = xr::SwapchainCreateInfo {
        create_flags,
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

fn create_lobby_swapchain_pair(
    xr_session: &xr::Session<xr::OpenGlEs>,
    resolution: UVec2,
    format: u32,
    prefer_static: bool,
) -> Result<([xr::Swapchain<xr::OpenGlEs>; 2], LobbySwapchainMode), String> {
    if prefer_static {
        match create_swapchain_pair(
            xr_session,
            resolution,
            format,
            xr::SwapchainCreateFlags::STATIC_IMAGE,
        ) {
            Ok(pair) => return Ok((pair, LobbySwapchainMode::StaticImage)),
            Err(err) => {
                warn!(
                    "Huawei OpenXR static lobby swapchain creation failed ({err}); falling back to per-frame lobby rendering"
                );
            }
        }
    }

    let pair = create_swapchain_pair(
        xr_session,
        resolution,
        format,
        xr::SwapchainCreateFlags::EMPTY,
    )?;
    Ok((pair, LobbySwapchainMode::PerFrame))
}

fn render_lobby_swapchains(
    xr_session: &xr::Session<xr::OpenGlEs>,
    swapchains: &mut [xr::Swapchain<xr::OpenGlEs>; 2],
    lobby_renderer: &HuaweiFramebufferRenderer,
) -> xr::Result<()> {
    for (eye, swapchain) in swapchains.iter_mut().enumerate() {
        huawei_acquire_swapchain_image(xr_session, swapchain)?;
        huawei_wait_swapchain_image(xr_session, swapchain, xr::Duration::INFINITE)?;
        lobby_renderer.render_view(eye);
        huawei_release_swapchain_image(xr_session, swapchain)?;
    }
    lobby_renderer.flush();
    Ok(())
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
    let lobby_resolution = UVec2::splat(HUAWEI_LOBBY_TEXTURE_SIDE as u32);
    let (mut lobby_swapchains, initial_lobby_mode) =
        create_lobby_swapchain_pair(&xr_session, lobby_resolution, GL_RGBA8, true)?;
    let mut lobby_state = HuaweiLobbyState::new(initial_lobby_mode);
    egl_context.make_current();
    diag_log(&format!(
        "lobby swapchains created ({}x{}, mode={initial_lobby_mode:?})",
        lobby_resolution.x, lobby_resolution.y,
    ));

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
    let view_space = xr_session
        .create_reference_space(xr::ReferenceSpaceType::VIEW, xr::Posef::IDENTITY)
        .map_err(|err| format!("create VIEW reference space failed: {err}"))?;
    let (stage_space_type, stage_space) = match xr_session
        .create_reference_space(xr::ReferenceSpaceType::STAGE, xr::Posef::IDENTITY)
    {
        Ok(space) => (xr::ReferenceSpaceType::STAGE, space),
        Err(err) => {
            warn!("STAGE reference space unavailable on Huawei runtime ({err}); using LOCAL");
            let local_space = xr_session
                .create_reference_space(xr::ReferenceSpaceType::LOCAL, xr::Posef::IDENTITY)
                .map_err(|local_err| format!("create LOCAL reference space failed: {local_err}"))?;
            (xr::ReferenceSpaceType::LOCAL, local_space)
        }
    };
    diag_log(&format!("reference spaces ready: stage={stage_space_type:?}"));

    let lobby_renderer = HuaweiFramebufferRenderer::new(
        Rc::clone(&egl_context),
        lobby_resolution,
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
    let mut last_stream_view_params = [default_view_param; 2];
    let mut last_controller_poses = [Pose::default(); 2];
    let mut controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
    let mut head_velocity_estimator = input::HuaweiVelocityEstimator::default();
    let mut last_poll_timestamp: Option<Duration> = None;
    let mut frame_telemetry = FrameTelemetryState::default();
    let mut last_palm_poses = [Pose::default(); 2];
    let mut view_config_sent = false;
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
                        if stream_renderer.is_none() {
                            lobby_state.mark_dirty();
                        }
                        core_ctx.resume();
                        diag_log("SessionState::READY -> session started");
                    }
                    xr::SessionState::STOPPING => {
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
                    if lobby_renderer.update_hud_message(&message) {
                        lobby_state.mark_dirty();
                    }
                }
                ClientCoreEvent::StreamingStarted(config) => {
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
                    stream_swapchains = Some(create_swapchain_pair(
                        &xr_session,
                        resolution,
                        GL_RGBA8,
                        xr::SwapchainCreateFlags::EMPTY,
                    )?);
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
                    stream_config = Some(parsed);
                    view_config_sent = false;
                    last_stream_view_params = last_view_params;
                    logged_first_stream_frame = false;
                    logged_first_decoded_frame = false;
                    head_velocity_estimator.reset();
                    controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
                    last_poll_timestamp = None;
                    frame_telemetry.reset();
                }
                ClientCoreEvent::StreamingStopped => {
                    diag_log("StreamingStopped -> returning to lobby");
                    stream_renderer = None;
                    decoder = None;
                    stream_swapchains = None;
                    stream_config = None;
                    head_velocity_estimator.reset();
                    controller_velocity_estimators = [input::HuaweiVelocityEstimator::default(); 2];
                    last_poll_timestamp = None;
                    frame_telemetry.reset();
                    lobby_state.mark_dirty();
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

        let (flags, views) = xr_session
            .locate_views(
                xr::ViewConfigurationType::PRIMARY_STEREO,
                frame_state.predicted_display_time,
                &stage_space,
            )
            .map_err(|err| format!("locate_views failed: {err}"))?;

        if flags.contains(xr::ViewStateFlags::ORIENTATION_VALID) && views.len() >= 2 {
            last_view_params = [
                ViewParams {
                    pose: crate::from_xr_pose(views[0].pose),
                    fov: crate::from_xr_fov(views[0].fov),
                },
                ViewParams {
                    pose: crate::from_xr_pose(views[1].pose),
                    fov: crate::from_xr_fov(views[1].fov),
                },
            ];
        }

        let frame_poll_deadline = Instant::now() + frame_interval.mul_f32(0.8);
        let (frame_timestamp, hardware_buffer, should_report_frame) =
            if let Some((_, source)) = &mut decoder
                && let Some(frame) = source.get_frame_until(frame_poll_deadline)
            {
                let should_report = frame_telemetry.should_report(frame.timestamp, frame.is_reused)
                    && !frame.buffer_ptr.is_null();
                (frame.timestamp, frame.buffer_ptr, should_report)
            } else {
                (display_time, ptr::null_mut(), false)
            };

        if stream_renderer.is_some() {
            let int_ctx = interaction_context.read();
            let _ = xr_session.sync_actions(&[(&int_ctx.action_set).into()]);

            let buttons = interaction::update_buttons(
                &xr_session,
                Platform::HuaweiVrGlass,
                &int_ctx.button_actions,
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
                    if !view_config_sent
                        && let Ok((vflags, poll_views)) = xr_session.locate_views(
                            xr::ViewConfigurationType::PRIMARY_STEREO,
                            poll_xr_time,
                            &stage_space,
                        )
                        && vflags.contains(
                            xr::ViewStateFlags::POSITION_VALID
                                | xr::ViewStateFlags::ORIENTATION_VALID,
                        )
                        && poll_views.len() >= 2
                    {
                        let local_views = [
                            ViewParams {
                                pose: head_pose.inverse() * crate::from_xr_pose(poll_views[0].pose),
                                fov: crate::from_xr_fov(poll_views[0].fov),
                            },
                            ViewParams {
                                pose: head_pose.inverse() * crate::from_xr_pose(poll_views[1].pose),
                                fov: crate::from_xr_fov(poll_views[1].fov),
                            },
                        ];
                        let centered_views = orthogonal_views_preserving_fov(local_views);
                        core_ctx.send_view_params(centered_views);
                        view_config_sent = true;
                        diag_log(&format!(
                            "LocalViewParams sent: head={:?}, raw_v0={:?}, sent_l={:?}, sent_r={:?}",
                            head_pose.position,
                            crate::from_xr_vec3(poll_views[0].pose.position),
                            centered_views[0].pose.position,
                            centered_views[1].pose.position,
                        ));
                    }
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

        let resolution = stream_config
            .as_ref()
            .map(|c| alvr_graphics::compute_target_view_resolution(c.view_resolution, &c.upscaling))
            .unwrap_or(lobby_resolution);

        if should_report_frame
            && let Some(metadata) = core_ctx.report_compositor_start(frame_timestamp)
        {
            last_stream_view_params = metadata.view_params;
        }

        if let Some(renderer) = &stream_renderer {
            let swapchains = stream_swapchains.as_mut().unwrap_or(&mut lobby_swapchains);
            for (eye, swapchain) in swapchains.iter_mut().enumerate() {
                huawei_acquire_swapchain_image(&xr_session, swapchain)
                    .map_err(|err| format!("acquire_image eye {eye} failed: {err}"))?;
                huawei_wait_swapchain_image(&xr_session, swapchain, xr::Duration::INFINITE)
                    .map_err(|err| format!("wait_image eye {eye} failed: {err}"))?;
                unsafe { renderer.render_view(hardware_buffer, eye) };
                huawei_release_swapchain_image(&xr_session, swapchain)
                    .map_err(|err| format!("release_image eye {eye} failed: {err}"))?;
            }
        } else {
            let action = lobby_state.frame_action();
            if action == LobbyFrameAction::RecreateAndRender {
                let (new_lobby_swapchains, lobby_mode) = create_lobby_swapchain_pair(
                    &xr_session,
                    lobby_resolution,
                    GL_RGBA8,
                    lobby_state.prefers_static_swapchain(),
                )?;
                lobby_swapchains = new_lobby_swapchains;
                lobby_state.on_swapchains_created(lobby_mode);
            }

            if action != LobbyFrameAction::ReuseExisting {
                if let Err(err) =
                    render_lobby_swapchains(&xr_session, &mut lobby_swapchains, &lobby_renderer)
                {
                    if lobby_state.prefers_static_swapchain() {
                        warn!(
                            "Huawei OpenXR static lobby render failed ({err}); falling back to per-frame lobby rendering"
                        );
                        lobby_state.fallback_to_per_frame();
                        lobby_swapchains = create_swapchain_pair(
                            &xr_session,
                            lobby_resolution,
                            GL_RGBA8,
                            xr::SwapchainCreateFlags::EMPTY,
                        )?;
                        render_lobby_swapchains(
                            &xr_session,
                            &mut lobby_swapchains,
                            &lobby_renderer,
                        )
                        .map_err(|fallback_err| {
                            format!("fallback lobby swapchain render failed: {fallback_err}")
                        })?;
                    } else {
                        error!("Huawei OpenXR lobby swapchain render failed: {err}");
                        diag_log(&format!("lobby swapchain render failed: {err}"));
                        break 'render_loop;
                    }
                }
                lobby_state.mark_rendered();
            }
        }

        let active_swapchains = stream_swapchains.as_ref().unwrap_or(&lobby_swapchains);

        let output_view_params = if stream_renderer.is_some() {
            last_stream_view_params
        } else {
            last_view_params
        };
        let rect = xr::Rect2Di {
            offset: xr::Offset2Di { x: 0, y: 0 },
            extent: xr::Extent2Di {
                width: resolution.x as i32,
                height: resolution.y as i32,
            },
        };
        let projection_views = [
            xr::CompositionLayerProjectionView::new()
                .pose(crate::to_xr_pose(output_view_params[0].pose))
                .fov(crate::to_xr_fov(output_view_params[0].fov))
                .sub_image(
                    xr::SwapchainSubImage::new()
                        .swapchain(&active_swapchains[0])
                        .image_array_index(0)
                        .image_rect(rect),
                ),
            xr::CompositionLayerProjectionView::new()
                .pose(crate::to_xr_pose(output_view_params[1].pose))
                .fov(crate::to_xr_fov(output_view_params[1].fov))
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
        let end_time = if stream_renderer.is_some() && !hardware_buffer.is_null() {
            crate::to_xr_time(Duration::max(
                frame_timestamp,
                display_time.saturating_sub(Duration::from_secs(1)),
            ))
        } else {
            frame_state.predicted_display_time
        };
        if let Err(err) = xr_frame_stream.end(end_time, xr::EnvironmentBlendMode::OPAQUE, &[&layer])
        {
            if stream_renderer.is_none() && lobby_state.prefers_static_swapchain() {
                warn!(
                    "Huawei OpenXR static lobby submission failed ({err}); falling back to per-frame lobby rendering"
                );
                lobby_state.fallback_to_per_frame();
                lobby_swapchains = create_swapchain_pair(
                    &xr_session,
                    lobby_resolution,
                    GL_RGBA8,
                    xr::SwapchainCreateFlags::EMPTY,
                )?;
                let _ = xr_frame_stream.end(
                    frame_state.predicted_display_time,
                    xr::EnvironmentBlendMode::OPAQUE,
                    &[],
                );
                continue;
            }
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

    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn static_lobby_renders_once_then_reuses_until_dirty() {
        let mut state = HuaweiLobbyState::new(LobbySwapchainMode::StaticImage);
        assert!(state.prefers_static_swapchain());
        assert_eq!(
            state.frame_action(),
            LobbyFrameAction::RenderCurrentSwapchains
        );

        state.mark_rendered();
        assert_eq!(state.frame_action(), LobbyFrameAction::ReuseExisting);
        assert_eq!(state.frame_action(), LobbyFrameAction::ReuseExisting);

        // HUD message change requires recreating STATIC_IMAGE swapchains before re-acquiring.
        state.mark_dirty();
        assert_eq!(state.frame_action(), LobbyFrameAction::RecreateAndRender);

        state.on_swapchains_created(LobbySwapchainMode::StaticImage);
        assert_eq!(
            state.frame_action(),
            LobbyFrameAction::RenderCurrentSwapchains
        );

        state.mark_rendered();
        assert_eq!(state.frame_action(), LobbyFrameAction::ReuseExisting);
    }

    #[test]
    fn streaming_stopped_and_fallback_transitions() {
        let mut state = HuaweiLobbyState::new(LobbySwapchainMode::StaticImage);
        state.mark_rendered();
        assert_eq!(state.frame_action(), LobbyFrameAction::ReuseExisting);

        // Returning to lobby after StreamingStopped marks newly created swapchains for redraw.
        state.on_swapchains_created(LobbySwapchainMode::StaticImage);
        assert_eq!(
            state.frame_action(),
            LobbyFrameAction::RenderCurrentSwapchains
        );
        state.mark_rendered();
        assert_eq!(state.frame_action(), LobbyFrameAction::ReuseExisting);

        // Runtime failure switches permanently to per-frame lobby rendering.
        state.fallback_to_per_frame();
        assert!(!state.prefers_static_swapchain());
        assert_eq!(
            state.frame_action(),
            LobbyFrameAction::RenderCurrentSwapchains
        );
        state.mark_rendered();
        assert_eq!(
            state.frame_action(),
            LobbyFrameAction::RenderCurrentSwapchains
        );
    }
}
