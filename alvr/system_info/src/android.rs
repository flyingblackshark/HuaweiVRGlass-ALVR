use crate::{
    AndroidThreadPriority, ThermalStatus,
    wifi_lock::{WifiLockOps, WifiLockOutcome, WifiLockSlot},
};
use alvr_common::{info, parking_lot::Mutex, warn};
use jni::{
    Env, JavaVM,
    errors::Result as JniResult,
    jni_sig, jni_str,
    objects::{Global, JObject, JObjectArray, JString},
    refs::Reference,
    strings::JNIStr,
    sys::jobject,
};
use std::{
    ffi::CStr,
    net::{IpAddr, Ipv4Addr},
    sync::LazyLock,
};

pub const MICROPHONE_PERMISSION: &str = "android.permission.RECORD_AUDIO";

const FLAG_KEEP_SCREEN_ON: i32 = 0x0000_0080;

static WIFI_LOCK: LazyLock<Mutex<WifiLockSlot<Global<JObject<'static>>>>> =
    LazyLock::new(|| Mutex::new(WifiLockSlot::default()));
static MULTICAST_LOCK: LazyLock<Mutex<WifiLockSlot<Global<JObject<'static>>>>> =
    LazyLock::new(|| Mutex::new(WifiLockSlot::default()));

fn clear_jni_exception(env: &Env<'_>) {
    if env.exception_check() {
        env.exception_clear();
    }
}

fn jni_err(env: &Env<'_>, context: &str, err: jni::errors::Error) -> String {
    clear_jni_exception(env);
    format!("{context}: {err}")
}

fn get_api_level_with_env(env: &mut Env<'_>) -> Result<i32, String> {
    env.get_static_field(
        jni_str!("android/os/Build$VERSION"),
        jni_str!("SDK_INT"),
        jni_sig!("I"),
    )
    .and_then(|value| value.i())
    .map_err(|err| jni_err(env, "Build.VERSION.SDK_INT", err))
}

pub fn vm() -> JavaVM {
    unsafe { JavaVM::from_raw(ndk_context::android_context().vm().cast()) }
}

pub fn context() -> jobject {
    ndk_context::android_context().context().cast()
}

/// Requests missing permissions together without waiting for the user's response.
pub fn try_get_permissions(permissions: &[&str]) {
    vm().attach_current_thread(|env| {
        let mut missing_permissions = Vec::new();
        for permission in permissions {
            let permission = env.new_string(permission)?;
            let permission_status = env
                .call_method(
                    unsafe { JObject::global_kind_from_raw(context()) },
                    jni_str!("checkSelfPermission"),
                    jni_sig!("(Ljava/lang/String;)I"),
                    &[(&permission).into()],
                )?
                .i()?;

            if permission_status != 0 {
                missing_permissions.push(permission);
            }
        }

        if !missing_permissions.is_empty() {
            let permissions =
                JObjectArray::<JString>::new(env, missing_permissions.len(), JString::null())?;
            for (index, permission) in missing_permissions.iter().enumerate() {
                permissions.set_element(env, index, permission)?;
            }

            env.call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("requestPermissions"),
                jni_sig!("([Ljava/lang/String;I)V"),
                &[(&permissions).into(), 0.into()],
            )?;
            // todo: handle case where permission is rejected
        }

        JniResult::Ok(())
    })
    .unwrap();
}

pub fn try_get_permission(permission: &str) {
    try_get_permissions(&[permission]);
}

pub fn build_string(ty: &CStr) -> String {
    vm().attach_current_thread(|env| {
        let jname = env
            .get_static_field(
                jni_str!("android/os/Build"),
                JNIStr::from_cstr(ty).unwrap(),
                jni_sig!("Ljava/lang/String;"),
            )?
            .l()?;
        JniResult::Ok(env.cast_local::<JString>(jname)?.to_string())
    })
    .unwrap()
}

pub fn device_name() -> String {
    build_string(c"DEVICE")
}

pub fn model_name() -> String {
    build_string(c"MODEL")
}

pub fn manufacturer_name() -> String {
    build_string(c"MANUFACTURER")
}

pub fn product_name() -> String {
    build_string(c"PRODUCT")
}

fn try_get_system_service<'a>(
    env: &mut Env<'a>,
    service_name: &str,
) -> Result<JObject<'a>, String> {
    let service_str = env
        .new_string(service_name)
        .map_err(|err| jni_err(env, "new_string(service_name)", err))?;
    let service = env
        .call_method(
            unsafe { JObject::global_kind_from_raw(context()) },
            jni_str!("getSystemService"),
            jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
            &[(&service_str).into()],
        )
        .and_then(|value| value.l())
        .map_err(|err| jni_err(env, &format!("getSystemService({service_name})"), err))?;
    if service.is_null() {
        return Err(format!("getSystemService({service_name}) returned null"));
    }
    Ok(service)
}

fn get_system_service<'a>(env: &mut Env<'a>, service_name: &str) -> JniResult<JObject<'a>> {
    let service_str = env.new_string(service_name)?;

    env.call_method(
        unsafe { JObject::global_kind_from_raw(context()) },
        jni_str!("getSystemService"),
        jni_sig!("(Ljava/lang/String;)Ljava/lang/Object;"),
        &[(&service_str).into()],
    )?
    .l()
}

// Note: tried and failed to use libc
pub fn local_ip() -> IpAddr {
    vm().attach_current_thread(|env| {
        let wifi_manager = get_system_service(env, "wifi")?;
        let wifi_info = env
            .call_method(
                wifi_manager,
                jni_str!("getConnectionInfo"),
                jni_sig!("()Landroid/net/wifi/WifiInfo;"),
                &[],
            )?
            .l()?;
        let ip_i32 = env
            .call_method(wifi_info, jni_str!("getIpAddress"), jni_sig!("()I"), &[])?
            .i()?;

        let ip_arr = ip_i32.to_le_bytes();

        JniResult::Ok(IpAddr::V4(Ipv4Addr::new(
            ip_arr[0], ip_arr[1], ip_arr[2], ip_arr[3],
        )))
    })
    .unwrap()
}

struct JniWifiLockOps<'env, 'local> {
    env: &'env mut Env<'local>,
}

impl WifiLockOps for JniWifiLockOps<'_, '_> {
    type Lock = Global<JObject<'static>>;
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
                jni_str!("createWifiLock"),
                jni_sig!("(ILjava/lang/String;)Landroid/net/wifi/WifiManager$WifiLock;"),
                &[lock_mode.into(), (&wifi_lock_jstring).into()],
            )
            .and_then(|value| value.l())
            .map_err(|err| jni_err(self.env, "WifiManager.createWifiLock", err))?;

        if wifi_lock.is_null() {
            return Err("WifiManager.createWifiLock returned null".to_owned());
        }

        self.env
            .call_method(
                &wifi_lock,
                jni_str!("setReferenceCounted"),
                jni_sig!("(Z)V"),
                &[false.into()],
            )
            .map_err(|err| jni_err(self.env, "WifiLock.setReferenceCounted", err))?;

        self.env
            .new_global_ref(&wifi_lock)
            .map_err(|err| jni_err(self.env, "new_global_ref(WifiLock)", err))
    }

    fn is_held(&mut self, lock: &Self::Lock) -> Result<bool, Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("isHeld"), jni_sig!("()Z"), &[])
            .and_then(|value| value.z())
            .map_err(|err| jni_err(self.env, "WifiLock.isHeld", err))
    }

    fn acquire(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("acquire"), jni_sig!("()V"), &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "WifiLock.acquire", err))
    }

    fn release(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("release"), jni_sig!("()V"), &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "WifiLock.release", err))
    }
}

struct JniMulticastLockOps<'env, 'local> {
    env: &'env mut Env<'local>,
}

impl WifiLockOps for JniMulticastLockOps<'_, '_> {
    type Lock = Global<JObject<'static>>;
    type Error = String;

    fn create_lock(&mut self) -> Result<Self::Lock, Self::Error> {
        let wifi_manager = try_get_system_service(self.env, "wifi")?;
        let multicast_lock_jstring = self
            .env
            .new_string("alvr_multicast_lock")
            .map_err(|err| jni_err(self.env, "new_string(alvr_multicast_lock)", err))?;
        let multicast_lock = self
            .env
            .call_method(
                &wifi_manager,
                jni_str!("createMulticastLock"),
                jni_sig!("(Ljava/lang/String;)Landroid/net/wifi/WifiManager$MulticastLock;"),
                &[(&multicast_lock_jstring).into()],
            )
            .and_then(|value| value.l())
            .map_err(|err| jni_err(self.env, "WifiManager.createMulticastLock", err))?;

        if multicast_lock.is_null() {
            return Err("WifiManager.createMulticastLock returned null".to_owned());
        }

        self.env
            .call_method(
                &multicast_lock,
                jni_str!("setReferenceCounted"),
                jni_sig!("(Z)V"),
                &[false.into()],
            )
            .map_err(|err| jni_err(self.env, "MulticastLock.setReferenceCounted", err))?;

        self.env
            .new_global_ref(&multicast_lock)
            .map_err(|err| jni_err(self.env, "new_global_ref(MulticastLock)", err))
    }

    fn is_held(&mut self, lock: &Self::Lock) -> Result<bool, Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("isHeld"), jni_sig!("()Z"), &[])
            .and_then(|value| value.z())
            .map_err(|err| jni_err(self.env, "MulticastLock.isHeld", err))
    }

    fn acquire(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("acquire"), jni_sig!("()V"), &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "MulticastLock.acquire", err))
    }

    fn release(&mut self, lock: &Self::Lock) -> Result<(), Self::Error> {
        self.env
            .call_method(lock.as_ref(), jni_str!("release"), jni_sig!("()V"), &[])
            .map(|_| ())
            .map_err(|err| jni_err(self.env, "MulticastLock.release", err))
    }
}

// This is needed to avoid wifi scans that disrupt streaming.
// Code inspired from https://github.com/Meumeu/WiVRn/blob/master/client/application.cpp
pub fn set_wifi_lock(enabled: bool) {
    if let Err(err) = vm().attach_current_thread(|env| -> JniResult<()> {
        let mut slot = WIFI_LOCK.lock();
        let mut ops = JniWifiLockOps { env };
        match slot.set(enabled, &mut ops) {
            Ok(WifiLockOutcome::Acquired | WifiLockOutcome::Released | WifiLockOutcome::NoOp) => {}
            Ok(WifiLockOutcome::Mismatch { expected, actual }) => {
                warn!("Failed to set wifi lock: expected {expected}, got {actual}");
            }
            Err(err) => {
                warn!("Failed to set wifi lock ({enabled}): {err}");
            }
        }

        Ok(())
    }) {
        warn!("Failed to attach thread for wifi lock: {err}");
    }
}

pub fn set_multicast_lock(enabled: bool) {
    if let Err(err) = vm().attach_current_thread(|env| -> JniResult<()> {
        let mut slot = MULTICAST_LOCK.lock();
        let mut ops = JniMulticastLockOps { env };
        match slot.set(enabled, &mut ops) {
            Ok(WifiLockOutcome::Acquired | WifiLockOutcome::Released | WifiLockOutcome::NoOp) => {}
            Ok(WifiLockOutcome::Mismatch { expected, actual }) => {
                warn!("Failed to set multicast lock: expected {expected}, got {actual}");
            }
            Err(err) => {
                warn!("Failed to set multicast lock ({enabled}): {err}");
            }
        }

        Ok(())
    }) {
        warn!("Failed to attach thread for multicast lock: {err}");
    }
}

// Applies FLAG_KEEP_SCREEN_ON and capability-gated sustained performance mode for NativeActivity
// builds. All JNI failures are caught and cleared so optional platform features never crash startup.
pub fn configure_vr_window() {
    if let Err(err) = vm().attach_current_thread(|env| -> JniResult<()> {
        let activity = unsafe { JObject::global_kind_from_raw(context()) };
        let window = match env
            .call_method(
                &activity,
                jni_str!("getWindow"),
                jni_sig!("()Landroid/view/Window;"),
                &[],
            )
            .and_then(|value| value.l())
        {
            Ok(window) if !window.is_null() => window,
            Ok(_) => {
                warn!("Activity.getWindow() returned null; skipping VR window configuration");
                return Ok(());
            }
            Err(err) => {
                let msg = jni_err(env, "Activity.getWindow", err);
                warn!("Failed to get Android window: {msg}");
                return Ok(());
            }
        };

        if let Err(err) = env.call_method(
            &window,
            jni_str!("addFlags"),
            jni_sig!("(I)V"),
            &[FLAG_KEEP_SCREEN_ON.into()],
        ) {
            let msg = jni_err(env, "Window.addFlags(FLAG_KEEP_SCREEN_ON)", err);
            warn!("Failed to set FLAG_KEEP_SCREEN_ON: {msg}");
        }

        let power_manager = match try_get_system_service(env, "power") {
            Ok(pm) => pm,
            Err(err) => {
                warn!("Failed to get PowerManager for sustained performance mode: {err}");
                return Ok(());
            }
        };

        let supported = match env
            .call_method(
                &power_manager,
                jni_str!("isSustainedPerformanceModeSupported"),
                jni_sig!("()Z"),
                &[],
            )
            .and_then(|value| value.z())
        {
            Ok(supported) => supported,
            Err(err) => {
                let msg = jni_err(
                    env,
                    "PowerManager.isSustainedPerformanceModeSupported",
                    err,
                );
                warn!("Failed to query sustained performance mode support: {msg}");
                return Ok(());
            }
        };

        if supported {
            match env.call_method(
                &window,
                jni_str!("setSustainedPerformanceMode"),
                jni_sig!("(Z)V"),
                &[true.into()],
            ) {
                Ok(_) => info!("Enabled Android sustained performance mode"),
                Err(err) => {
                    let msg = jni_err(env, "Window.setSustainedPerformanceMode", err);
                    warn!("Failed to enable Android sustained performance mode: {msg}");
                }
            }
        } else {
            info!("Android sustained performance mode not supported on this device");
        }

        Ok(())
    }) {
        warn!("Failed to attach thread for VR window configuration: {err}");
    }
}

pub fn set_current_thread_priority(thread_name: &str, priority: AndroidThreadPriority) -> bool {
    match vm().attach_current_thread(|env| -> JniResult<bool> {
        match env.call_static_method(
            jni_str!("android/os/Process"),
            jni_str!("setThreadPriority"),
            jni_sig!("(I)V"),
            &[priority.as_nice().into()],
        ) {
            Ok(_) => Ok(true),
            Err(err) => {
                let msg = jni_err(env, "Process.setThreadPriority", err);
                warn!(
                    "Failed to set Android thread priority for {thread_name} to {priority:?} (nice {}): {msg}",
                    priority.as_nice()
                );
                Ok(false)
            }
        }
    }) {
        Ok(ok) => ok,
        Err(err) => {
            warn!("Failed to attach thread {thread_name} for priority elevation: {err}");
            false
        }
    }
}

pub fn get_thermal_status() -> Option<ThermalStatus> {
    match vm().attach_current_thread(|env| -> JniResult<Option<ThermalStatus>> {
        let api_level = match get_api_level_with_env(env) {
            Ok(level) => level,
            Err(err) => {
                warn!("Failed to query Android API level for thermal status: {err}");
                return Ok(None);
            }
        };

        if api_level < 29 {
            return Ok(None);
        }

        let power_manager = match try_get_system_service(env, "power") {
            Ok(pm) => pm,
            Err(err) => {
                warn!("Failed to get PowerManager for thermal status: {err}");
                return Ok(None);
            }
        };

        let raw_status = match env
            .call_method(
                &power_manager,
                jni_str!("getCurrentThermalStatus"),
                jni_sig!("()I"),
                &[],
            )
            .and_then(|value| value.i())
        {
            Ok(status) => status,
            Err(err) => {
                let msg = jni_err(env, "PowerManager.getCurrentThermalStatus", err);
                warn!("Failed to query Android thermal status: {msg}");
                return Ok(None);
            }
        };

        Ok(ThermalStatus::from_android_status(raw_status))
    }) {
        Ok(status) => status,
        Err(err) => {
            warn!("Failed to attach thread for thermal status query: {err}");
            None
        }
    }
}

pub fn get_battery_status() -> (f32, bool) {
    vm().attach_current_thread(|env| {
        let intent_action_jstring = env.new_string("android.intent.action.BATTERY_CHANGED")?;
        let intent_filter = env.new_object(
            jni_str!("android/content/IntentFilter"),
            jni_sig!("(Ljava/lang/String;)V"),
            &[(&intent_action_jstring).into()],
        )?;
        let battery_intent = env
            .call_method(
                unsafe { JObject::global_kind_from_raw(context()) },
                jni_str!("registerReceiver"),
                jni_sig!(
                    "(Landroid/content/BroadcastReceiver;Landroid/content/IntentFilter;)Landroid/content/Intent;"
                ),
                &[(&JObject::null()).into(), (&intent_filter).into()],
            )?
            .l()?;

        fn get_battery_value<'a>(
            env: &mut Env<'a>,
            battery_intent: &JObject,
            key: &str,
        ) -> JniResult<i32> {
            let key_jstring = env.new_string(key)?;
            env.call_method(
                battery_intent,
                jni_str!("getIntExtra"),
                jni_sig!("(Ljava/lang/String;I)I"),
                &[(&key_jstring).into(), (-1).into()],
            )?
            .i()
        }

        let level = get_battery_value(env, &battery_intent, "level")?;
        let scale = get_battery_value(env, &battery_intent, "scale")?;
        let plugged = get_battery_value(env, &battery_intent, "plugged")?;

        JniResult::Ok((level as f32 / scale as f32, plugged > 0))
    })
    .unwrap()
}
