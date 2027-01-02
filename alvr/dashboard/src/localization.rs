use crate::dashboard::components::presets::schema::PresetSchemaNode;
use eframe::egui::{Context, FontData, FontDefinitions, FontFamily};
use settings_schema::{SchemaEntry, SchemaNode};
use std::{
    collections::HashMap,
    sync::{Arc, LazyLock},
};

static SETTINGS_NAMES: LazyLock<HashMap<String, String>> = LazyLock::new(|| {
    serde_json::from_str(include_str!("../resources/zh_cn_settings.json")).unwrap()
});

static SETTINGS_HELP: LazyLock<HashMap<String, String>> =
    LazyLock::new(|| serde_json::from_str(include_str!("../resources/zh_cn_help.json")).unwrap());

pub fn install_chinese_font(context: &Context) {
    let mut fonts = FontDefinitions::default();
    fonts.font_data.insert(
        "noto_sans_cjk_sc".into(),
        Arc::new(FontData::from_static(include_bytes!(
            "../resources/NotoSansCJKsc-Regular.otf"
        ))),
    );

    for family in [FontFamily::Proportional, FontFamily::Monospace] {
        fonts
            .families
            .entry(family)
            .or_default()
            .insert(0, "noto_sans_cjk_sc".into());
    }

    context.set_fonts(fonts);
}

pub fn tab_label(label: &'static str) -> &'static str {
    match label {
        "🔌  Devices" => "🔌  设备",
        "📈  Statistics" => "📈  统计",
        "🔧  Settings" => "🔧  设置",
        "💾  Installation" => "💾  安装",
        "📝  Logs" => "📝  日志",
        "🐞  Debug" => "🐞  调试",
        "ℹ  About" => "ℹ  关于",
        _ => label,
    }
}

pub fn schema_help(text: &str) -> String {
    SETTINGS_HELP
        .get(text)
        .cloned()
        .unwrap_or_else(|| ui_text(text))
}

pub fn ui_text(text: &str) -> String {
    let translated = match text {
        "Presets" => "预设",
        "Device preset" => "设备预设",
        "Huawei VR Glass" => "华为 VR Glass",
        "Disabled" => "禁用",
        "Enabled" => "启用",
        "Default" => "默认",
        "Set" => "设置",
        "Automatic" => "自动",
        "Maximum" => "最大",
        "Custom" => "自定义",
        "Static" => "静态",
        "Dynamic" => "动态",
        "Constant" => "固定",
        "Adaptive" => "自适应",
        "Absolute" => "绝对分辨率",
        "Scale" => "缩放比例",
        "Blend" => "混合",
        "Passthrough" => "透视",
        "Hysteresis threshold" => "滞回阈值",
        "Binary to scalar" => "二值转标量",
        "Remap" => "重新映射",
        "Local floor" => "本地地面",
        "Local" => "本地",
        "Yaw" => "仅偏航角",
        "Tilted" => "倾斜模式",
        "Best effort" => "尽力而为",
        "Class selector" => "类别选择器",
        "Assured forwarding" => "保证转发",
        "Expedited forwarding" => "加速转发",
        "Body tracking" | "Body Tracking" => "身体追踪",
        "Object tracking" | "Object Tracking" => "物体追踪",
        "Full body" => "全身",
        "Fake Vive tracker" | "Fake Vive Trackers" => "模拟 Vive Tracker",
        "By index" => "按索引",
        "By name (substring)" => "按名称（包含文本）",
        "Main" => "主配置",
        "Baseline" => "兼容配置",
        "Average buffering" => "平均缓冲",
        "Batch size" => "批处理大小",
        "Duration" => "持续时间",
        "Encoder thread count" => "编码线程数",
        "Maximum bitrate" => "最大码率",
        "Minimum bitrate" => "最小码率",
        "Maximum buffering" => "最大缓冲",
        "Maximum decoder latency" => "最大解码延迟",
        "Maximum network latency" => "最大网络延迟",
        "Minimum duration" => "最短持续时间",
        "Minimum IDR interval" => "最短 IDR 间隔",
        "Prediction" => "预测",
        "Preferred FPS" => "首选帧率",
        "Quality preset" => "画质预设",
        "Type" => "类型",
        "1/4 resolution" => "四分之一分辨率",
        "10-bit encoding" => "10 位编码",
        "Center region height" => "中心区域高度",
        "Center region width" => "中心区域宽度",
        "Center shift X" => "中心区域水平偏移",
        "Center shift Y" => "中心区域垂直偏移",
        "Clamp HDR extended range" => "限制 HDR 扩展范围",
        "Client receive buffer size" => "客户端接收缓冲区",
        "Client send buffer size" => "客户端发送缓冲区",
        "Client-side post-processing" => "客户端后处理",
        "Enable HDR" => "启用 HDR",
        "Enable High-Motion Quality Boost" => "启用高运动画质增强",
        "Enable Pre-analysis" => "启用预分析",
        "Enable VBAQ/CAQ" => "启用 VBAQ/CAQ",
        "Encoding Gamma" => "编码伽马",
        "Force HDR sRGB Correction" => "强制 HDR sRGB 校正",
        "Force software encoding" => "强制软件编码",
        "Foveation offset" => "注视点偏移",
        "FPS reset threshold multiplier" => "帧率重置阈值倍数",
        "Full range color" => "全范围色彩",
        "Headset microphone" => "头显麦克风",
        "Headset speaker" => "头显扬声器",
        "Horizontal edge ratio" => "水平边缘比例",
        "HSV Chroma Key" => "HSV 色度键",
        "RGB Chroma Key" => "RGB 色度键",
        "Mute desktop audio when streaming" => "串流时静音桌面音频",
        "Open and close SteamVR with dashboard" => "随控制台启动和关闭 SteamVR",
        "Override for 10-bit encoding" => "覆盖客户端 10 位编码设置",
        "Override for encoding gamma" => "覆盖客户端编码伽马",
        "Override for full range color" => "覆盖客户端全范围色彩",
        "Override for HDR" => "覆盖客户端 HDR 设置",
        "Software (CPU) encoding" => "软件（CPU）编码",
        "Start video recording at client connection" => "客户端连接后开始录像",
        "Streamer receive buffer size" => "串流端接收缓冲区",
        "Streamer send buffer size" => "串流端发送缓冲区",
        "Vertical edge ratio" => "垂直边缘比例",
        "Very Low (width: 3072)" => "极低（宽度：3072）",
        "Low (width: 3712)" => "低（宽度：3712）",
        "Medium (width: 4288)" => "中（宽度：4288）",
        "High (width: 5184)" => "高（宽度：5184）",
        "Ultra (width: 5632)" => "超高（宽度：5632）",
        "Extreme (width: 6080)" => "极致（宽度：6080）",
        "Speed" => "速度优先",
        "Balanced" => "均衡",
        "Quality" => "画质优先",
        "Light" => "轻度",
        "Medium" => "中等",
        "High" => "高",
        "System Default" => "系统默认",
        "ALVR bindings" => "ALVR 按键映射",
        "Hand tracking interaction" => "手势交互",
        "Eye and face tracking" => "眼动与面部追踪",
        "Preset not applied" => "未套用预设",
        "Resolution" => "分辨率",
        "Preferred framerate" => "首选帧率",
        "Codec preset" => "编码格式预设",
        "Encoder preset" => "编码器预设",
        "Foveation preset" => "注视点编码预设",
        "Choosing too high resolution (commonly 'High (width: 5184)') may result in high latency or black screen." => {
            "分辨率过高（通常为“高（宽度：5184）”）可能导致高延迟或黑屏。"
        }
        "Select Huawei VR Glass to apply the verified 1.0x scale, 70 Hz, H.264, 14 Mbps, TCP, 1-frame buffering, and balanced foveated encoding profile." => {
            "选择华为 VR Glass 以应用已验证配置：1.0x 分辨率缩放、70 Hz、H.264、14 Mbps、TCP、1 帧缓冲并启用均衡注视点编码。"
        }
        "You can change the default audio device from the system taskbar tray (bottom right)" => {
            "可在系统任务栏右下角切换默认音频设备"
        }
        _ => text,
    };

    translated.to_owned()
}

fn localize_strings(id: &str, strings: &mut HashMap<String, String>) {
    if let Some(display_name) = strings.get("display_name").cloned() {
        strings.insert("display_name".into(), ui_text(&display_name));
    } else if let Some(localized) = SETTINGS_NAMES.get(id) {
        strings.insert("display_name".into(), localized.clone());
    }

    if let Some(help) = strings.get("help").cloned() {
        strings.insert("help".into(), schema_help(&help));
    }

    if let Some(notice) = strings.get("notice").cloned() {
        strings.insert("notice".into(), schema_help(&notice));
    }
}

fn localize_entry<T>(entry: &mut SchemaEntry<T>, localize_content: impl FnOnce(&mut T)) {
    localize_strings(&entry.name, &mut entry.strings);
    localize_content(&mut entry.content);
}

/// Recursively localizes a `settings_schema::SchemaNode` tree in place using `zh_cn_settings.json`
/// and `zh_cn_help.json`, avoiding inline localization edits across dashboard widget files.
pub fn localize_schema_node(node: &mut SchemaNode) {
    match node {
        SchemaNode::Section { entries, .. } => {
            for entry in entries {
                localize_entry(entry, localize_schema_node);
            }
        }
        SchemaNode::Choice { variants, .. } => {
            for variant in variants {
                localize_entry(variant, |content| {
                    if let Some(inner) = content {
                        localize_schema_node(inner);
                    }
                });
            }
        }
        SchemaNode::Optional { content, .. } | SchemaNode::Switch { content, .. } => {
            localize_schema_node(content);
        }
        SchemaNode::Vector {
            default_element, ..
        } => {
            localize_schema_node(default_element);
        }
        SchemaNode::Dictionary { default_value, .. } => {
            localize_schema_node(default_value);
        }
        SchemaNode::Array(elements) => {
            for element in elements {
                localize_schema_node(element);
            }
        }
        _ => {}
    }
}

/// Localizes a dashboard `PresetSchemaNode` while keeping option names and
/// `default_option_display_name` synchronized.
pub fn localize_preset_schema(mut schema: PresetSchemaNode) -> PresetSchemaNode {
    if let PresetSchemaNode::HigherOrderChoice(ref mut choice) = schema {
        choice.name = ui_text(&choice.name);
        choice.default_option_display_name = ui_text(&choice.default_option_display_name);
        for key in ["help", "notice"] {
            if let Some(value) = choice.strings.get(key).map(String::to_owned) {
                choice.strings.insert(key.into(), schema_help(&value));
            }
        }
        for option in &mut choice.options {
            option.display_name = ui_text(&option.display_name);
            if let Some(content) = option.content.take() {
                option.content = Some(localize_preset_schema(content));
            }
        }
    }

    schema
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        dashboard::components::presets::{PresetControl, builtin_schema},
        huawei_preset,
    };
    use alvr_session::{Settings, session_settings_default};

    #[test]
    fn chinese_resources_are_complete_and_parseable() {
        assert_eq!(SETTINGS_NAMES.len(), 240);
        assert_eq!(SETTINGS_HELP.len(), 98);
        assert!(include_bytes!("../resources/NotoSansCJKsc-Regular.otf").len() > 1_000_000);
    }

    #[test]
    fn schema_localization_populates_chinese_display_names() {
        let mut schema = Settings::schema(session_settings_default());
        localize_schema_node(&mut schema);

        let SchemaNode::Section { entries, .. } = schema else {
            panic!("root settings schema must be a section");
        };
        let video_entry = entries.iter().find(|e| e.name == "video").unwrap();
        assert_eq!(
            video_entry.strings.get("display_name").map(String::as_str),
            SETTINGS_NAMES.get("video").map(String::as_str)
        );
    }

    #[test]
    fn localized_presets_construct_cleanly() {
        let _device =
            PresetControl::new(localize_preset_schema(huawei_preset::device_preset_schema()));
        let _resolution =
            PresetControl::new(localize_preset_schema(builtin_schema::resolution_schema()));
        let _framerate =
            PresetControl::new(localize_preset_schema(builtin_schema::framerate_schema()));
        let _codec =
            PresetControl::new(localize_preset_schema(builtin_schema::codec_preset_schema()));
    }

    #[test]
    fn codec_preset_notice_reflects_intel_arc_h264_support() {
        let PresetSchemaNode::HigherOrderChoice(choice) = builtin_schema::codec_preset_schema()
        else {
            panic!("codec_preset_schema must be a higher-order choice");
        };
        let notice = choice
            .strings
            .get("notice")
            .expect("codec_preset_schema must contain a notice");
        assert!(!notice.contains("NOT supported on Intel ARC"));
        assert!(notice.contains("Intel oneVPL"));
    }

    #[test]
    fn intel_low_power_help_is_localized() {
        let schema = Settings::schema(session_settings_default());
        let SchemaNode::Section { entries, .. } = schema else {
            panic!("root settings schema must be a section");
        };
        let video = entries.iter().find(|e| e.name == "video").unwrap();
        let SchemaNode::Section {
            entries: video_entries,
            ..
        } = &video.content
        else {
            panic!("video must be a section");
        };
        let encoder = video_entries
            .iter()
            .find(|e| e.name == "encoder_config")
            .unwrap();
        let SchemaNode::Section {
            entries: encoder_entries,
            ..
        } = &encoder.content
        else {
            panic!("encoder_config must be a section");
        };
        let intel = encoder_entries.iter().find(|e| e.name == "intel").unwrap();
        let SchemaNode::Section {
            entries: intel_entries,
            ..
        } = &intel.content
        else {
            panic!("intel must be a section");
        };
        let low_power = intel_entries
            .iter()
            .find(|e| e.name == "low_power_mode")
            .unwrap();
        let help = low_power
            .strings
            .get("help")
            .expect("low_power_mode must have help text");
        assert!(
            SETTINGS_HELP.contains_key(help),
            "zh_cn_help.json must contain a translation for low_power_mode help text"
        );
    }
}
