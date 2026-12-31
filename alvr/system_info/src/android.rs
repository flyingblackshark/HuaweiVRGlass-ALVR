use crate::{
    wifi_lock::{WifiLockOps, WifiLockOutcome, WifiLockSlot},
    AndroidThreadPriority, ThermalStatus,
};
use alvr_common::{info, once_cell::sync::Lazy, parking_lot::Mutex, warn};
use jni::{
    objects::{GlobalRef, JObject},
    sys::jobject,
    JNIEnv, JavaVM,
};
use std::net::{IpAddr, Ipv4Addr};

pub const MICROPHONE_PERMISSION: &str = "android.permission.RECORD_AUDIO";

const FLAG_KEEP_SCREEN_ON: i32 = 0x0000_0080;

static WIFI_LOCK: Lazy<Mutex<WifiLockSlot<GlobalRef>>> =
    Lazy::new(|| Mutex::new(WifiLockSlot::default()));

fn clear_jni_exception(env: &mut JNIEnv<'_>) {
    if env.exception_check().unwrap_or(false) {
        let _ = env.exception_clear();
    }
}

fn jni_err(env: &mut JNIEnv<'_>, context: &str, err: jni::errors::Error) -> String {
    clear_jni_exception(env);
    format!("{context}: {err}")
}

fn get_api_level_with_env(env: &mut JNIEnv<'_>) -> Result<i32, String> {
    env.get_static_field("android/os/Build$VERSION", "SDK_INT", "I")
        .and_then(|value| value.i())
        .map_err(|err| jni_err(env, "Build.VERSION.SDK_INT", err))
}

pub fn vm() -> JavaVM {
    unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()).unwrap() }
}

pub fn context() -> jobject {
    ndk_context::android_context().context().cast()
}

pub fn try_get_permission(permission: &str) {
    let vm = vm();
    let mut env = vm.attach_current_thread().unwrap();

    let mic_perm_jstring = env.new_string(permission).unwrap();

    let permission_status = env
        .call_method(
            unsafe { JObject::from_raw(context()) },
            "checkSelfPermission",
            "(Ljava/lang/String;)I",
            &[(&mic_perm_jstring).into()],
        )
        .unwrap()
        .i()
        .unwrap();

    if permission_status != 0 {
        let string_class = env.find_class("java/lang/String").unwrap();
        let perm_array = env
            .new_object_array(1, string_class, mic_perm_jstring)
            .unwrap();

        env.call_method(
            unsafe { JObject::from_raw(context()) },
            "requestPermissions",
            "([Ljava/lang/String;I)V",
            &[(&perm_array).into(), 0.into()],
        )
        .unwrap();

        // todo: handle case where permission is rejected
    }
}

pub fn build_string(ty: &str) -> String {
    let vm = vm();
    let mut env = vm.attach_current_thread().unwrap();

    let jname = env
        .get_static_field("android/os/Build", ty, "Ljava/lang/String;")
        .unwrap()
        .l()
        .unwrap();
    let name_raw = env.get_string((&jname).into()).unwrap();

    name_raw.to_string_lossy().as_ref().to_owned()
}

pub fn device_name() -> String {
    build_string("DEVICE")
}

pub fn model_name() -> String {
    build_string("MODEL")
}

pub fn manufacturer_name() -> String {
    build_string("MANUFACTURER")
}

pub fn product_name() -> String {
    build_string("PRODUCT")
}

fn try_get_system_service<'a>(
    env: &mut JNIEnv<'a>,
    service_name: &str,
) -> Result<JObject<'a>, String> {
    let service_str = env
        .new_string(service_name)
        .map_err(|err| jni_err(env, "new_string(service_name)", err))?;
    let activity = unsafe { JObject::from_raw(context()) };
    let service = env
        .call_method(
            &activity,
            "getSystemService",
            "(Ljava/lang/String;)Ljava/lang/Object;",
            &[(&service_str).into()],
        )
        .and_then(|value| value.l())
        .map_err(|err| jni_err(env, &format!("getSystemService({service_name})"), err))?;
    if service.is_null() {
        return Err(format!("getSystemService({service_name}) returned null"));
    }
    Ok(service)
}

fn get_system_service<'a>(env: &mut JNIEnv<'a>, service_name: &str) -> JObject<'a> {
    try_get_system_service(env, service_name).unwrap()
}

// Note: tried and failed to use libc
pub fn local_ip() -> IpAddr {
    let vm = vm();
    let mut env = vm.attach_current_thread().unwrap();

    let wifi_manager = get_system_service(&mut env, "wifi");
    let wifi_info = env
        .call_method(
            wifi_manager,
            "getConnectionInfo",
            "()Landroid/net/wifi/WifiInfo;",
            &[],
        )
        .unwrap()
        .l()
        .unwrap();
    let ip_i32 = env
        .call_method(wifi_info, "getIpAddress", "()I", &[])
        .unwrap()
        .i()
        .unwrap();

    let ip_arr = ip_i32.to_le_bytes();

    IpAddr::V4(Ipv4Addr::new(ip_arr[0], ip_arr[1], ip_arr[2], ip_arr[3]))
}

struct JniWifiLockOps<'env, 'local> {
    env: &'env mut JNIEnv<'local>,
}

impl WifiLockOps for JniWifiLockOps<'_, '_> {
    type Lock = GlobalRef;
    type Error = String;

    fn create_lock(&mut self) -> Result<Self::Lock, Self::Error> {
        let wifi_manager = try_get_system_service(self.env, "wifi")?;
        let api_level = get_api_level_with_env(self.env).unwrap_or(0);
        let lock_mode = if api_level >= 29 {
            // Recommended for virtual reality since it disables WIFI scans
            4 // WIFI_MODE_FULL_LOW_LATENCY
        } else {
            3 // WIFI_MODE_FULL_HIGH_PERF
        };

        let wifi_lock_jstring = self
            .env
            .new_string("alvr_wifi_lock")
            .map_err(|err| jni_err(self.env, "new_string(alvr_wifi_lock)", err))?;
        let wifi_lock = self
            .env
            .call_method(
                &wifi_manager,
                "createWifiLock",
                "(ILjava/lang/String;)Landroid/net/wifi/WifiManager$WifiLock;",
                &[lock_mode.into(), (&wifi_lock_jstring).into()],
            )
            .and_then(|value| value.l())
            .map_err(|err| jni_err(self.env, "WifiManager.createWifiLock", err))?;

        if wifi_lock.is_null() {
            return Err("WifiManager.createWifiLock returned null".to_owned());
        }

        self.env
            .call_method(&wifi_lock, "setReferenceCounted", "(Z)V", &[false.into()])
            .map_err(|err| jni_err(self.env, "WifiLock.setReferenceCounted", err))?;

        self.env
            .new_global_ref(&wifi_lock)
            .map_err(|err| jni_err(self.env, "new_global_ref(WifiLock)", err))
    }

    fn is_held(&mut self, lock: &Self::Lock) -> Result<bool, Self::Error> {
        self.env
            .call_method(lock.as_obj(), "isHeld", "()Z", &[])
            .and_then(|value| value.z())
            .map_err(|err| jni_err(self.env, "WifiLock.isHeld", err))
    }

    fn acquire(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_obj(), "acquire", "()V", &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "WifiLock.acquire", err))
    }

    fn release(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_obj(), "release", "()V", &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "WifiLock.release", err))
    }
}

// This is needed to avoid wifi scans that disrupt streaming.
// Code inspired from https://github.com/Meumeu/WiVRn/blob/master/client/application.cpp
pub fn set_wifi_lock(enabled: bool) {
    let vm = vm();
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(err) => {
            warn!("Failed to attach thread for wifi lock: {err}");
            return;
        }
    };

    let mut slot = WIFI_LOCK.lock();
    let mut ops = JniWifiLockOps { env: &mut env };
    match slot.set(enabled, &mut ops) {
        Ok(WifiLockOutcome::Acquired | WifiLockOutcome::Released | WifiLockOutcome::NoOp) => (),
        Ok(WifiLockOutcome::Mismatch { expected, actual }) => {
            warn!("Failed to set wifi lock: expected {expected}, got {actual}");
        }
        Err(err) => {
            warn!("Failed to set wifi lock ({enabled}): {err}");
        }
    }
}

// Applies FLAG_KEEP_SCREEN_ON and capability-gated sustained performance mode for NativeActivity
// builds. All JNI failures are caught and cleared so optional platform features never crash startup.
pub fn configure_vr_window() {
    let vm = vm();
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(err) => {
            warn!("Failed to attach thread for VR window configuration: {err}");
            return;
        }
    };

    let activity = unsafe { JObject::from_raw(context()) };
    let window = match env
        .call_method(&activity, "getWindow", "()Landroid/view/Window;", &[])
        .and_then(|value| value.l())
    {
        Ok(window) if !window.is_null() => window,
        Ok(_) => {
            warn!("Activity.getWindow() returned null; skipping VR window configuration");
            return;
        }
        Err(err) => {
            let msg = jni_err(&mut env, "Activity.getWindow", err);
            warn!("Failed to get Android window: {msg}");
            return;
        }
    };

    if let Err(err) = env.call_method(&window, "addFlags", "(I)V", &[FLAG_KEEP_SCREEN_ON.into()]) {
        let msg = jni_err(&mut env, "Window.addFlags(FLAG_KEEP_SCREEN_ON)", err);
        warn!("Failed to set FLAG_KEEP_SCREEN_ON: {msg}");
    }

    let power_manager = match try_get_system_service(&mut env, "power") {
        Ok(pm) => pm,
        Err(err) => {
            warn!("Failed to get PowerManager for sustained performance mode: {err}");
            return;
        }
    };

    let supported = match env
        .call_method(
            &power_manager,
            "isSustainedPerformanceModeSupported",
            "()Z",
            &[],
        )
        .and_then(|value| value.z())
    {
        Ok(supported) => supported,
        Err(err) => {
            let msg = jni_err(
                &mut env,
                "PowerManager.isSustainedPerformanceModeSupported",
                err,
            );
            warn!("Failed to query sustained performance mode support: {msg}");
            return;
        }
    };

    if supported {
        match env.call_method(
            &window,
            "setSustainedPerformanceMode",
            "(Z)V",
            &[true.into()],
        ) {
            Ok(_) => info!("Enabled Android sustained performance mode"),
            Err(err) => {
                let msg = jni_err(&mut env, "Window.setSustainedPerformanceMode", err);
                warn!("Failed to enable Android sustained performance mode: {msg}");
            }
        }
    } else {
        info!("Android sustained performance mode not supported on this device");
    }
}

pub fn set_current_thread_priority(thread_name: &str, priority: AndroidThreadPriority) -> bool {
    let vm = vm();
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(err) => {
            warn!("Failed to attach thread {thread_name} for priority elevation: {err}");
            return false;
        }
    };

    match env.call_static_method(
        "android/os/Process",
        "setThreadPriority",
        "(I)V",
        &[priority.as_nice().into()],
    ) {
        Ok(_) => true,
        Err(err) => {
            let msg = jni_err(&mut env, "Process.setThreadPriority", err);
            warn!(
                "Failed to set Android thread priority for {thread_name} to {priority:?} (nice {}): {msg}",
                priority.as_nice()
            );
            false
        }
    }
}

pub fn get_thermal_status() -> Option<ThermalStatus> {
    let vm = vm();
    let mut env = match vm.attach_current_thread() {
        Ok(env) => env,
        Err(err) => {
            warn!("Failed to attach thread for thermal status query: {err}");
            return None;
        }
    };

    let api_level = match get_api_level_with_env(&mut env) {
        Ok(level) => level,
        Err(err) => {
            warn!("Failed to query Android API level for thermal status: {err}");
            return None;
        }
    };

    if api_level < 29 {
        return None;
    }

    let power_manager = match try_get_system_service(&mut env, "power") {
        Ok(pm) => pm,
        Err(err) => {
            warn!("Failed to get PowerManager for thermal status: {err}");
            return None;
        }
    };

    let raw_status = match env
        .call_method(&power_manager, "getCurrentThermalStatus", "()I", &[])
        .and_then(|value| value.i())
    {
        Ok(status) => status,
        Err(err) => {
            let msg = jni_err(&mut env, "PowerManager.getCurrentThermalStatus", err);
            warn!("Failed to query Android thermal status: {msg}");
            return None;
        }
    };

    ThermalStatus::from_android_status(raw_status)
}

pub fn get_battery_status() -> (f32, bool) {
    let vm = vm();
    let mut env = vm.attach_current_thread().unwrap();

    let intent_action_jstring = env
        .new_string("android.intent.action.BATTERY_CHANGED")
        .unwrap();
    let intent_filter = env
        .new_object(
            "android/content/IntentFilter",
            "(Ljava/lang/String;)V",
            &[(&intent_action_jstring).into()],
        )
        .unwrap();
    let battery_intent = env
        .call_method(
            unsafe { JObject::from_raw(context()) },
            "registerReceiver",
            "(Landroid/content/BroadcastReceiver;Landroid/content/IntentFilter;)Landroid/content/Intent;",
            &[(&JObject::null()).into(), (&intent_filter).into()],
        )
        .unwrap()
        .l()
        .unwrap();

    let level_jstring = env.new_string("level").unwrap();
    let level = env
        .call_method(
            &battery_intent,
            "getIntExtra",
            "(Ljava/lang/String;I)I",
            &[(&level_jstring).into(), (-1).into()],
        )
        .unwrap()
        .i()
        .unwrap();
    let scale_jstring = env.new_string("scale").unwrap();
    let scale = env
        .call_method(
            &battery_intent,
            "getIntExtra",
            "(Ljava/lang/String;I)I",
            &[(&scale_jstring).into(), (-1).into()],
        )
        .unwrap()
        .i()
        .unwrap();

    let plugged_jstring = env.new_string("plugged").unwrap();
    let plugged = env
        .call_method(
            &battery_intent,
            "getIntExtra",
            "(Ljava/lang/String;I)I",
            &[(&plugged_jstring).into(), (-1).into()],
        )
        .unwrap()
        .i()
        .unwrap();

    (level as f32 / scale as f32, plugged > 0)
}
