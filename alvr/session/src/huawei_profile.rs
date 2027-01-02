use crate::settings::{
    BitrateModeDefaultVariant, CodecTypeDefaultVariant, FrameSizeAbsoluteDefault, FrameSizeDefault,
    FrameSizeDefaultVariant, SettingsDefault, SocketTransportDefaultVariant,
    session_settings_default,
};
use settings_schema::OptionalDefault;

pub const HUAWEI_VIEW_RESOLUTION_SCALE: f32 = 1.0;
pub const HUAWEI_VIEW_RESOLUTION_ABSOLUTE_WIDTH: u32 = 1536;
pub const HUAWEI_VIEW_RESOLUTION_ABSOLUTE_HEIGHT: u32 = 1536;
pub const HUAWEI_PREFERRED_FPS: f32 = 70.0;
pub const HUAWEI_BITRATE_CONSTANT_MBPS: u64 = 14;
pub const HUAWEI_FOVEATED_ENCODING_ENABLED: bool = true;
pub const HUAWEI_FOVEATED_CENTER_SIZE: [f32; 2] = [0.5, 0.5];
pub const HUAWEI_FOVEATED_CENTER_SHIFT: [f32; 2] = [0.0, 0.0];
pub const HUAWEI_FOVEATED_EDGE_RATIO: [f32; 2] = [4.0, 4.0];
pub const HUAWEI_MAX_BUFFERING_FRAMES: f32 = 1.0;
pub const HUAWEI_MAX_QUEUED_SERVER_VIDEO_FRAMES: usize = 1;
pub const HUAWEI_CLIENT_DISCOVERY_ENABLED: bool = false;

/// Applies the verified Huawei VR Glass streaming profile over upstream ALVR defaults.
pub fn apply_huawei_vr_glass_defaults(settings: &mut SettingsDefault) {
    let view_resolution = FrameSizeDefault {
        variant: FrameSizeDefaultVariant::Scale,
        Scale: HUAWEI_VIEW_RESOLUTION_SCALE,
        Absolute: FrameSizeAbsoluteDefault {
            width: HUAWEI_VIEW_RESOLUTION_ABSOLUTE_WIDTH,
            height: OptionalDefault {
                set: false,
                content: HUAWEI_VIEW_RESOLUTION_ABSOLUTE_HEIGHT,
            },
        },
    };

    settings.video.transcoding_view_resolution = view_resolution.clone();
    settings.video.emulated_headset_view_resolution = view_resolution;
    settings.video.preferred_fps = HUAWEI_PREFERRED_FPS;
    settings.video.max_buffering_frames = HUAWEI_MAX_BUFFERING_FRAMES;
    settings.video.bitrate.mode.variant = BitrateModeDefaultVariant::ConstantMbps;
    settings.video.bitrate.mode.ConstantMbps = HUAWEI_BITRATE_CONSTANT_MBPS;
    settings.video.preferred_codec.variant = CodecTypeDefaultVariant::H264;
    settings.video.foveated_encoding.enabled = HUAWEI_FOVEATED_ENCODING_ENABLED;
    settings.video.foveated_encoding.content.center_size.content = HUAWEI_FOVEATED_CENTER_SIZE;
    settings
        .video
        .foveated_encoding
        .content
        .center_shift
        .content = HUAWEI_FOVEATED_CENTER_SHIFT;
    settings.video.foveated_encoding.content.edge_ratio.content = HUAWEI_FOVEATED_EDGE_RATIO;

    settings
        .connection
        .preferred_stream_transports
        .video
        .variant = SocketTransportDefaultVariant::Tcp;
    settings
        .connection
        .preferred_stream_transports
        .game_audio
        .variant = SocketTransportDefaultVariant::Tcp;
    settings
        .connection
        .preferred_stream_transports
        .microphone
        .variant = SocketTransportDefaultVariant::Tcp;
    settings
        .connection
        .preferred_stream_transports
        .tracking
        .variant = SocketTransportDefaultVariant::Tcp;
    settings
        .connection
        .preferred_stream_transports
        .haptics
        .variant = SocketTransportDefaultVariant::Tcp;
    settings
        .connection
        .preferred_stream_transports
        .statistics
        .variant = SocketTransportDefaultVariant::Tcp;
    settings.connection.client_discovery.enabled = HUAWEI_CLIENT_DISCOVERY_ENABLED;
    settings.connection.max_queued_server_video_frames = HUAWEI_MAX_QUEUED_SERVER_VIDEO_FRAMES;
}

pub fn huawei_session_settings_default() -> SettingsDefault {
    let mut settings = session_settings_default();
    apply_huawei_vr_glass_defaults(&mut settings);
    settings
}
