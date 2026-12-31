use jni::{
    JavaVM,
    objects::{JClass, JObject, JValue},
    strings::JNIString,
};
use openxr as xr;
use std::path::Path;

pub const HUAWEI_OPENXR_LOADER: &str = "libxr_loader.so";
pub const HUAWEI_OPENXR_API_VERSION: xr::Version = xr::Version::new(1, 0, 3);

/// Loads Huawei's proprietary OpenXR loader (`libxr_loader.so`) via upstream `openxr` 0.21
/// dynamic loading, avoiding any forked `openxrs` crate.
pub fn load_openxr_entry() -> Result<xr::Entry, xr::LoadError> {
    unsafe { xr::Entry::load_from(Path::new(HUAWEI_OPENXR_LOADER)) }
}

pub fn application_info() -> xr::ApplicationInfo<'static> {
    xr::ApplicationInfo {
        application_name: "HelloXR",
        application_version: 0,
        engine_name: "",
        engine_version: 0,
        api_version: HUAWEI_OPENXR_API_VERSION,
    }
}

/// Invokes `com.huawei.hvr.LibUpdateClient.runUpdate()` through `jni` 0.22 so Huawei's VR SDK
/// service prepares `libxr_loader.so` before OpenXR instance creation.
pub fn initialize() -> Result<(), String> {
    let android_context = ndk_context::android_context();
    let vm = unsafe { JavaVM::from_raw(android_context.vm().cast()) };

    vm.attach_current_thread(|env| -> Result<(), String> {
        let activity = unsafe { JObject::from_raw(env, android_context.context().cast()) };
        let class_loader = env
            .call_method(
                &activity,
                JNIString::from("getClassLoader"),
                JNIString::from("()Ljava/lang/ClassLoader;"),
                &[],
            )
            .and_then(|value| value.l())
            .map_err(|error| format!("无法取得应用 ClassLoader：{error}"))?;
        let class_name = env
            .new_string("com.huawei.hvr.LibUpdateClient")
            .map_err(|error| format!("无法创建 bridge 类名：{error}"))?;
        let class_name_object = JObject::from(class_name);
        let client_class_object = env
            .call_method(
                &class_loader,
                JNIString::from("loadClass"),
                JNIString::from("(Ljava/lang/String;)Ljava/lang/Class;"),
                &[JValue::Object(&class_name_object)],
            )
            .and_then(|value| value.l())
            .map_err(|error| format!("APK 缺少华为 hvrbridge：{error}"))?;
        let client_class = JClass::from(client_class_object);
        let client = env
            .new_object(
                &client_class,
                JNIString::from("(Landroid/content/Context;)V"),
                &[JValue::Object(&activity)],
            )
            .map_err(|error| format!("无法创建华为运行时更新客户端：{error}"))?;
        let initialized = env
            .call_method(
                &client,
                JNIString::from("runUpdate"),
                JNIString::from("()Z"),
                &[],
            )
            .and_then(|value| value.z())
            .map_err(|error| format!("华为运行时更新调用失败：{error}"))?;

        // android-activity owns this global reference; avoid deleting it as a local ref.
        let _ = activity.into_raw();

        initialized
            .then_some(())
            .ok_or_else(|| "华为 VR SDK Service 初始化返回失败".into())
    })
    .map_err(|error| format!("无法附加 Java 线程：{error}"))?
}
