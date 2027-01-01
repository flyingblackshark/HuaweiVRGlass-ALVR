use jni::{
    JavaVM, jni_sig, jni_str,
    objects::{JClass, JObject},
    refs::Reference,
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

    let result: jni::errors::Result<Result<(), String>> = vm.attach_current_thread(|env| {
        let activity = unsafe { JObject::global_kind_from_raw(android_context.context().cast()) };
        let class_loader = match env
            .call_method(
                &activity,
                jni_str!("getClassLoader"),
                jni_sig!("()Ljava/lang/ClassLoader;"),
                &[],
            )
            .and_then(|value| value.l())
        {
            Ok(loader) => loader,
            Err(error) => return Ok(Err(format!("无法取得应用 ClassLoader：{error}"))),
        };
        let class_name = match env.new_string("com.huawei.hvr.LibUpdateClient") {
            Ok(name) => name,
            Err(error) => return Ok(Err(format!("无法创建 bridge 类名：{error}"))),
        };
        let client_class_object = match env
            .call_method(
                &class_loader,
                jni_str!("loadClass"),
                jni_sig!("(Ljava/lang/String;)Ljava/lang/Class;"),
                &[(&class_name).into()],
            )
            .and_then(|value| value.l())
        {
            Ok(obj) => obj,
            Err(error) => return Ok(Err(format!("APK 缺少华为 hvrbridge：{error}"))),
        };
        let client_class = match env.cast_local::<JClass>(client_class_object) {
            Ok(cls) => cls,
            Err(error) => return Ok(Err(format!("无法转换 hvrbridge 类型：{error}"))),
        };
        let client = match env.new_object(
            &client_class,
            jni_sig!("(Landroid/content/Context;)V"),
            &[(&activity).into()],
        ) {
            Ok(obj) => obj,
            Err(error) => return Ok(Err(format!("无法创建华为运行时更新客户端：{error}"))),
        };
        let initialized = match env
            .call_method(&client, jni_str!("runUpdate"), jni_sig!("()Z"), &[])
            .and_then(|value| value.z())
        {
            Ok(ok) => ok,
            Err(error) => return Ok(Err(format!("华为运行时更新调用失败：{error}"))),
        };

        Ok(initialized
            .then_some(())
            .ok_or_else(|| "华为 VR SDK Service 初始化返回失败".into()))
    });

    result.map_err(|error| format!("无法附加 Java 线程：{error}"))?
}
