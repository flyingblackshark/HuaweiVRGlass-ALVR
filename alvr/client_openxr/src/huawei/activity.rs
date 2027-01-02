#[cfg(target_os = "android")]
use alvr_common::{error, info, warn};
#[cfg(target_os = "android")]
use jni::{
    EnvUnowned,
    objects::{Global, JObject, JString},
    sys::{JNI_FALSE, JNI_TRUE, jboolean, jint, jlong},
};
#[cfg(target_os = "android")]
use std::sync::{
    OnceLock,
    atomic::{AtomicBool, Ordering},
};
use std::{
    sync::{
        Condvar, Mutex,
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
    },
    thread::JoinHandle,
    time::Duration,
};

const DEFAULT_STOP_TIMEOUT: Duration = Duration::from_millis(1500);

#[cfg(target_os = "android")]
static HUAWEI_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

#[cfg(target_os = "android")]
pub fn is_exit_requested() -> bool {
    HUAWEI_EXIT_REQUESTED.load(Ordering::Acquire)
}

#[cfg(target_os = "android")]
pub fn reset_exit_requested() {
    HUAWEI_EXIT_REQUESTED.store(false, Ordering::Release);
}

#[cfg(target_os = "android")]
pub fn request_exit() {
    HUAWEI_EXIT_REQUESTED.store(true, Ordering::Release);
}

struct RenderThreadHandle {
    join_handle: JoinHandle<()>,
    done_rx: Receiver<()>,
}

enum LifecyclePhase {
    Idle,
    Running(RenderThreadHandle),
    Stopping,
    TimedOut,
}

struct LifecycleState<C> {
    activity_ref: Option<C>,
    phase: LifecyclePhase,
}

#[derive(Debug, PartialEq, Eq)]
enum StopOutcome {
    Stopped,
    StoppedAfterPanic,
    AlreadyStopped,
    AlreadyStopping,
    TimedOut,
}

impl StopOutcome {
    fn is_clean(&self) -> bool {
        !matches!(self, Self::TimedOut)
    }
}

struct ActivityLifecycle<C> {
    state: Mutex<LifecycleState<C>>,
    condvar: Condvar,
}

impl<C> ActivityLifecycle<C> {
    fn new() -> Self {
        Self {
            state: Mutex::new(LifecycleState {
                activity_ref: None,
                phase: LifecyclePhase::Idle,
            }),
            condvar: Condvar::new(),
        }
    }

    fn start<Init, Spawn>(
        &self,
        wait_timeout: Duration,
        init_context: Init,
        release_context: impl FnOnce(),
        spawn_thread: Spawn,
    ) -> Result<(), String>
    where
        Init: FnOnce() -> Result<C, String>,
        Spawn: FnOnce(Sender<()>) -> Result<JoinHandle<()>, String>,
    {
        let mut state = self
            .state
            .lock()
            .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?;

        if matches!(state.phase, LifecyclePhase::Stopping) {
            let (guard, _) = self
                .condvar
                .wait_timeout_while(state, wait_timeout, |s| {
                    matches!(s.phase, LifecyclePhase::Stopping)
                })
                .map_err(|_| "等待 Huawei 渲染线程退出时发生锁错误".to_owned())?;
            state = guard;
        }

        match state.phase {
            LifecyclePhase::Running(_) => return Ok(()),
            LifecyclePhase::Stopping => {
                return Err("Huawei 渲染线程仍在退出，无法重新启动".to_owned());
            }
            LifecyclePhase::TimedOut => {
                return Err("Huawei 渲染线程上次退出超时，无法在当前进程重新启动".to_owned());
            }
            LifecyclePhase::Idle => {}
        }

        let activity_ref = init_context()?;
        let (done_tx, done_rx) = mpsc::channel();
        let join_handle = match spawn_thread(done_tx) {
            Ok(handle) => handle,
            Err(error) => {
                release_context();
                drop(activity_ref);
                return Err(error);
            }
        };

        state.activity_ref = Some(activity_ref);
        state.phase = LifecyclePhase::Running(RenderThreadHandle {
            join_handle,
            done_rx,
        });

        Ok(())
    }

    fn is_running(&self) -> bool {
        self.state
            .lock()
            .is_ok_and(|state| matches!(state.phase, LifecyclePhase::Running(_)))
    }

    fn stop(
        &self,
        timeout: Duration,
        request_exit: impl FnOnce(),
        release_context: impl FnOnce(),
    ) -> Result<StopOutcome, String> {
        request_exit();

        let render_thread = {
            let mut state = self
                .state
                .lock()
                .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?;

            match state.phase {
                LifecyclePhase::Idle => return Ok(StopOutcome::AlreadyStopped),
                LifecyclePhase::Stopping => return Ok(StopOutcome::AlreadyStopping),
                LifecyclePhase::TimedOut => return Ok(StopOutcome::TimedOut),
                LifecyclePhase::Running(_) => {
                    match std::mem::replace(&mut state.phase, LifecyclePhase::Stopping) {
                        LifecyclePhase::Running(handle) => handle,
                        _ => unreachable!(),
                    }
                }
            }
        };

        let wait_result = render_thread.done_rx.recv_timeout(timeout);
        match wait_result {
            Ok(()) | Err(RecvTimeoutError::Disconnected) => {
                let join_result = render_thread.join_handle.join();
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?;

                release_context();
                state.activity_ref = None;
                state.phase = LifecyclePhase::Idle;
                self.condvar.notify_all();

                if join_result.is_ok() && wait_result.is_ok() {
                    Ok(StopOutcome::Stopped)
                } else {
                    Ok(StopOutcome::StoppedAfterPanic)
                }
            }
            Err(RecvTimeoutError::Timeout) => {
                let mut state = self
                    .state
                    .lock()
                    .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?;
                state.phase = LifecyclePhase::TimedOut;
                self.condvar.notify_all();

                Ok(StopOutcome::TimedOut)
            }
        }
    }
}

#[cfg(target_os = "android")]
static ACTIVITY_LIFECYCLE: OnceLock<ActivityLifecycle<Global<JObject<'static>>>> = OnceLock::new();

#[cfg(target_os = "android")]
fn lifecycle() -> &'static ActivityLifecycle<Global<JObject<'static>>> {
    ACTIVITY_LIFECYCLE.get_or_init(ActivityLifecycle::new)
}

#[cfg(target_os = "android")]
pub fn spawn_huawei_rendering_thread(
    native_window: ndk::native_window::NativeWindow,
) -> std::thread::JoinHandle<()> {
    spawn_huawei_rendering_thread_with_signal(native_window, None)
}

#[cfg(target_os = "android")]
fn spawn_huawei_rendering_thread_with_signal(
    native_window: ndk::native_window::NativeWindow,
    done_tx: Option<Sender<()>>,
) -> std::thread::JoinHandle<()> {
    reset_exit_requested();

    std::thread::spawn(move || {
        let context = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) };
        vm.attach_current_thread(|_env| {
            alvr_system_info::set_current_thread_priority(
                "alvr-huawei-render",
                alvr_system_info::AndroidThreadPriority::UrgentDisplay,
            );
            let window_ptr = native_window.ptr().as_ptr().cast();
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                super::session::run(window_ptr);
            }));
            if let Err(payload) = result {
                let panic_msg = if let Some(msg) = payload.downcast_ref::<&str>() {
                    (*msg).to_owned()
                } else if let Some(msg) = payload.downcast_ref::<String>() {
                    msg.clone()
                } else {
                    "non-string panic payload".to_owned()
                };
                error!("[HVR-DIAG] Huawei render thread panicked: {panic_msg}");
                super::diag_log(&format!("render thread panicked: {panic_msg}"));
            }
            jni::errors::Result::Ok(())
        })
        .unwrap();

        if let Some(done_tx) = done_tx {
            let _ = done_tx.send(());
        }
    })
}

#[cfg(target_os = "android")]
fn start(
    env: &mut jni::Env<'_>,
    activity: &JObject<'_>,
    surface: &JObject<'_>,
) -> Result<(), String> {
    let vm = env
        .get_java_vm()
        .map_err(|error| format!("无法取得 Java VM：{error}"))?;
    let native_window = unsafe {
        ndk::native_window::NativeWindow::from_surface(env.get_raw().cast(), surface.as_raw())
    }
    .ok_or_else(|| "无法从 SurfaceHolder 取得 ANativeWindow".to_owned())?;

    info!(
        "[HVR-DIAG] Huawei Surface native window ready: {}x{}",
        native_window.width(),
        native_window.height()
    );

    lifecycle().start(
        DEFAULT_STOP_TIMEOUT,
        || {
            let activity_ref = env
                .new_global_ref(activity)
                .map_err(|error| format!("无法持有 Huawei Activity：{error}"))?;
            let activity_ptr = activity_ref.as_raw();
            unsafe {
                ndk_context::initialize_android_context(vm.get_raw().cast(), activity_ptr.cast());
            }
            Ok(activity_ref)
        },
        || unsafe { ndk_context::release_android_context() },
        |done_tx| {
            Ok(spawn_huawei_rendering_thread_with_signal(
                native_window,
                Some(done_tx),
            ))
        },
    )
}

#[cfg(target_os = "android")]
fn stop(timeout: Duration) -> Result<StopOutcome, String> {
    alvr_client_core::set_android_thermal_listener_registered(false);
    let outcome = lifecycle().stop(timeout, request_exit, || unsafe {
        ndk_context::release_android_context()
    })?;

    match outcome {
        StopOutcome::Stopped => {
            info!("[HVR-DIAG] Huawei Java Activity native resources stopped");
        }
        StopOutcome::StoppedAfterPanic => {
            warn!("[HVR-DIAG] Huawei render thread exited after panic; native resources released");
        }
        StopOutcome::AlreadyStopped | StopOutcome::AlreadyStopping => {
            info!("[HVR-DIAG] Huawei Java Activity stop ignored: {outcome:?}");
        }
        StopOutcome::TimedOut => {
            error!(
                "[HVR-DIAG] Huawei render thread did not exit within {} ms; keeping Android context alive for fallback kill",
                timeout.as_millis()
            );
        }
    }

    Ok(outcome)
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeSetManualServerIp<
    'local,
>(
    mut unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    server_address: JString<'local>,
) -> jboolean {
    alvr_client_core::init_logging();
    let outcome = unowned_env.with_env(|_env| -> Result<jboolean, jni::errors::Error> {
        let raw = if server_address.is_null() {
            String::new()
        } else {
            server_address.to_string()
        };

        match alvr_client_core::set_manual_server_address(Some(&raw)) {
            Ok(Some(addr)) => {
                info!("[HVR-DIAG] Manual server address configured: {addr}");
                Ok(JNI_TRUE)
            }
            Ok(None) => {
                info!("[HVR-DIAG] Manual server address cleared");
                Ok(JNI_TRUE)
            }
            Err(error) => {
                error!("[HVR-DIAG] Invalid manual server address '{raw}': {error}");
                Ok(JNI_FALSE)
            }
        }
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(target_os = "android")]
const PAIR_STATUS_TRUSTED: jint = 0;
#[cfg(target_os = "android")]
const PAIR_STATUS_PIN_REQUIRED: jint = 1;
#[cfg(target_os = "android")]
const PAIR_STATUS_PENDING_TRUST: jint = 2;
#[cfg(target_os = "android")]
const PAIR_STATUS_INVALID_PIN: jint = 3;
#[cfg(target_os = "android")]
const PAIR_STATUS_ALREADY_CONNECTED: jint = 4;
#[cfg(target_os = "android")]
const PAIR_STATUS_INVALID_REQUEST: jint = 5;
#[cfg(target_os = "android")]
const PAIR_STATUS_INVALID_ADDRESS: jint = -1;
#[cfg(target_os = "android")]
const PAIR_STATUS_UNREACHABLE: jint = -2;

#[cfg(target_os = "android")]
fn direct_response_to_jint(response: alvr_client_core::DirectConnectResponse) -> jint {
    match response {
        alvr_client_core::DirectConnectResponse::Accepted => PAIR_STATUS_TRUSTED,
        alvr_client_core::DirectConnectResponse::PinRequired => PAIR_STATUS_PIN_REQUIRED,
        alvr_client_core::DirectConnectResponse::PendingTrust => PAIR_STATUS_PENDING_TRUST,
        alvr_client_core::DirectConnectResponse::InvalidPin => PAIR_STATUS_INVALID_PIN,
        alvr_client_core::DirectConnectResponse::AlreadyConnected => PAIR_STATUS_ALREADY_CONNECTED,
        alvr_client_core::DirectConnectResponse::InvalidRequest(_) => PAIR_STATUS_INVALID_REQUEST,
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeSetClientHostname<
    'local,
>(
    mut unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    hostname: JString<'local>,
) -> jboolean {
    alvr_client_core::init_logging();
    let outcome = unowned_env.with_env(|_env| -> Result<jboolean, jni::errors::Error> {
        let raw = if hostname.is_null() {
            String::new()
        } else {
            hostname.to_string()
        };

        match alvr_client_core::set_client_hostname(&raw) {
            Ok(configured) => {
                info!("[HVR-DIAG] Client hostname configured: {configured}");
                Ok(JNI_TRUE)
            }
            Err(error) => {
                error!("[HVR-DIAG] Invalid client hostname '{raw}': {error}");
                Ok(JNI_FALSE)
            }
        }
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrLauncherActivity_nativeCheckPairingStatus<
    'local,
>(
    mut unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    server_address: JString<'local>,
    hostname: JString<'local>,
) -> jint {
    alvr_client_core::init_logging();
    let outcome = unowned_env.with_env(|_env| -> Result<jint, jni::errors::Error> {
        let raw_addr = if server_address.is_null() {
            String::new()
        } else {
            server_address.to_string()
        };
        let raw_hostname = if hostname.is_null() {
            String::new()
        } else {
            hostname.to_string()
        };

        let Ok(Some(target_addr)) = alvr_client_core::parse_manual_server_addr(&raw_addr) else {
            return Ok(PAIR_STATUS_INVALID_ADDRESS);
        };

        match alvr_client_core::check_direct_pairing_status(target_addr, &raw_hostname) {
            Ok(response) => Ok(direct_response_to_jint(response)),
            Err(err) => {
                warn!("[HVR-DIAG] Pairing status check to {target_addr} failed: {err}");
                Ok(PAIR_STATUS_UNREACHABLE)
            }
        }
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrLauncherActivity_nativeSubmitPairingPin<
    'local,
>(
    mut unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    server_address: JString<'local>,
    hostname: JString<'local>,
    display_name: JString<'local>,
    pairing_pin: JString<'local>,
) -> jint {
    alvr_client_core::init_logging();
    let outcome = unowned_env.with_env(|_env| -> Result<jint, jni::errors::Error> {
        let raw_addr = if server_address.is_null() {
            String::new()
        } else {
            server_address.to_string()
        };
        let raw_hostname = if hostname.is_null() {
            String::new()
        } else {
            hostname.to_string()
        };
        let raw_display_name = if display_name.is_null() {
            String::new()
        } else {
            display_name.to_string()
        };
        let raw_pin = if pairing_pin.is_null() {
            String::new()
        } else {
            pairing_pin.to_string()
        };

        let Ok(Some(target_addr)) = alvr_client_core::parse_manual_server_addr(&raw_addr) else {
            return Ok(PAIR_STATUS_INVALID_ADDRESS);
        };

        match alvr_client_core::submit_direct_pairing_pin(
            target_addr,
            &raw_hostname,
            &raw_display_name,
            &raw_pin,
        ) {
            Ok(response) => Ok(direct_response_to_jint(response)),
            Err(err) => {
                warn!("[HVR-DIAG] Pairing PIN submit to {target_addr} failed: {err}");
                if err.contains("PIN") {
                    Ok(PAIR_STATUS_INVALID_PIN)
                } else {
                    Ok(PAIR_STATUS_UNREACHABLE)
                }
            }
        }
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeStart<'local>(
    mut unowned_env: EnvUnowned<'local>,
    activity: JObject<'local>,
    surface: JObject<'local>,
) -> jboolean {
    alvr_client_core::init_logging();
    info!("[HVR-DIAG] Huawei Java Activity JNI entry entered");
    super::diag_log("nativeStart entered");
    let outcome = unowned_env.with_env(|env| -> Result<jboolean, jni::errors::Error> {
        match start(env, &activity, &surface) {
            Ok(()) => Ok(JNI_TRUE),
            Err(error) => {
                error!("[HVR-DIAG] Huawei Java Activity startup failed: {error}");
                super::diag_log(&format!("nativeStart failed: {error}"));
                Ok(JNI_FALSE)
            }
        }
    });
    outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeRequestStop<'local>(
    _unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
) {
    info!("[HVR-DIAG] Huawei Java Activity JNI request stop entered");
    request_exit();
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeStop<'local>(
    _unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    timeout_ms: jlong,
) -> jboolean {
    info!("[HVR-DIAG] Huawei Java Activity JNI stop entered");
    let timeout = if timeout_ms > 0 {
        Duration::from_millis(timeout_ms as u64)
    } else {
        DEFAULT_STOP_TIMEOUT
    };

    match stop(timeout) {
        Ok(outcome) if outcome.is_clean() => JNI_TRUE,
        Ok(_) => JNI_FALSE,
        Err(error) => {
            error!("[HVR-DIAG] Huawei Java Activity shutdown failed: {error}");
            JNI_FALSE
        }
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeOnThermalStatusChanged<
    'local,
>(
    _unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    raw_status: jint,
) {
    if !lifecycle().is_running() || is_exit_requested() {
        return;
    }

    if let Some(status) = alvr_system_info::ThermalStatus::from_android_status(raw_status) {
        alvr_client_core::report_android_thermal_status(status);
    } else {
        warn!("[HVR-DIAG] Ignoring unknown Android thermal status value: {raw_status}");
    }
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeSetThermalListenerRegistered<
    'local,
>(
    _unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
    registered: jboolean,
) {
    alvr_client_core::set_android_thermal_listener_registered(registered != JNI_FALSE);
}

#[cfg(target_os = "android")]
pub fn run_android_main(app: android_activity::AndroidApp) {
    use android_activity::{InputStatus, MainEvent, PollEvent};

    if let Err(error) = super::runtime::initialize() {
        error!("Huawei VR SDK Service bridge initialization failed: {error}");
    }

    let mut rendering_thread: Option<std::thread::JoinHandle<()>> = None;
    let mut should_quit = false;

    while !should_quit {
        app.poll_events(Some(Duration::from_millis(100)), |event| match event {
            PollEvent::Main(MainEvent::InitWindow { .. }) => {
                if rendering_thread.is_none()
                    && let Some(window) = app.native_window()
                {
                    rendering_thread = Some(spawn_huawei_rendering_thread(window));
                }
            }
            PollEvent::Main(MainEvent::Destroy) => {
                request_exit();
                should_quit = true;
            }
            PollEvent::Main(MainEvent::InputAvailable) => {
                if let Ok(mut iter) = app.input_events_iter() {
                    while iter.next(|_| InputStatus::Unhandled) {}
                }
            }
            _ => (),
        });
    }

    if let Some(thread) = rendering_thread {
        thread.join().unwrap();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{
        sync::{
            Arc, Barrier,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
    };

    struct TrackedActivityRef {
        drops: Arc<AtomicUsize>,
    }

    impl Drop for TrackedActivityRef {
        fn drop(&mut self) {
            self.drops.fetch_add(1, Ordering::SeqCst);
        }
    }

    #[test]
    fn start_stop_and_repeat_start_release_and_reinitialize_context() {
        let lifecycle = ActivityLifecycle::<TrackedActivityRef>::new();
        let init_count = Arc::new(AtomicUsize::new(0));
        let release_count = Arc::new(AtomicUsize::new(0));
        let ref_drops = Arc::new(AtomicUsize::new(0));

        for iteration in 1..=2 {
            let exit_flag = Arc::new(AtomicBool::new(false));
            let thread_exit_flag = Arc::clone(&exit_flag);
            let init_count_ref = Arc::clone(&init_count);
            let ref_drops_ref = Arc::clone(&ref_drops);

            lifecycle
                .start(
                    DEFAULT_STOP_TIMEOUT,
                    || {
                        init_count_ref.fetch_add(1, Ordering::SeqCst);
                        Ok(TrackedActivityRef {
                            drops: ref_drops_ref,
                        })
                    },
                    || {
                        release_count.fetch_add(1, Ordering::SeqCst);
                    },
                    |done_tx| {
                        Ok(thread::spawn(move || {
                            while !thread_exit_flag.load(Ordering::Acquire) {
                                thread::sleep(Duration::from_millis(5));
                            }
                            let _ = done_tx.send(());
                        }))
                    },
                )
                .expect("start should succeed");

            assert_eq!(init_count.load(Ordering::SeqCst), iteration);
            assert_eq!(release_count.load(Ordering::SeqCst), iteration - 1);
            assert_eq!(ref_drops.load(Ordering::SeqCst), iteration - 1);

            let outcome = lifecycle
                .stop(
                    Duration::from_millis(500),
                    || exit_flag.store(true, Ordering::Release),
                    || {
                        release_count.fetch_add(1, Ordering::SeqCst);
                    },
                )
                .expect("stop should succeed");

            assert_eq!(outcome, StopOutcome::Stopped);
            assert!(outcome.is_clean());
            assert_eq!(release_count.load(Ordering::SeqCst), iteration);
            assert_eq!(ref_drops.load(Ordering::SeqCst), iteration);
        }
    }

    #[test]
    fn double_stop_releases_context_only_once() {
        let lifecycle = Arc::new(ActivityLifecycle::<TrackedActivityRef>::new());
        let release_count = Arc::new(AtomicUsize::new(0));
        let ref_drops = Arc::new(AtomicUsize::new(0));
        let exit_flag = Arc::new(AtomicBool::new(false));
        let stop_gate = Arc::new(Barrier::new(2));

        let thread_exit_flag = Arc::clone(&exit_flag);
        let thread_stop_gate = Arc::clone(&stop_gate);
        let ref_drops_ref = Arc::clone(&ref_drops);

        lifecycle
            .start(
                DEFAULT_STOP_TIMEOUT,
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_ref,
                    })
                },
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
                |done_tx| {
                    Ok(thread::spawn(move || {
                        while !thread_exit_flag.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        thread_stop_gate.wait();
                        let _ = done_tx.send(());
                    }))
                },
            )
            .expect("start should succeed");

        let lifecycle_first = Arc::clone(&lifecycle);
        let exit_first = Arc::clone(&exit_flag);
        let release_first = Arc::clone(&release_count);
        let first_stop = thread::spawn(move || {
            lifecycle_first.stop(
                Duration::from_millis(500),
                || exit_first.store(true, Ordering::Release),
                || {
                    release_first.fetch_add(1, Ordering::SeqCst);
                },
            )
        });

        while !exit_flag.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }
        thread::sleep(Duration::from_millis(10));

        let concurrent_outcome = lifecycle
            .stop(
                Duration::from_millis(500),
                || exit_flag.store(true, Ordering::Release),
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("concurrent stop should succeed");
        assert_eq!(concurrent_outcome, StopOutcome::AlreadyStopping);

        stop_gate.wait();
        let first_outcome = first_stop
            .join()
            .expect("first stop thread should join")
            .expect("first stop should succeed");
        assert_eq!(first_outcome, StopOutcome::Stopped);

        let sequential_outcome = lifecycle
            .stop(
                Duration::from_millis(500),
                || exit_flag.store(true, Ordering::Release),
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("sequential second stop should succeed");
        assert_eq!(sequential_outcome, StopOutcome::AlreadyStopped);

        assert_eq!(release_count.load(Ordering::SeqCst), 1);
        assert_eq!(ref_drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn timeout_fallback_preserves_context_and_blocks_restart() {
        let lifecycle = ActivityLifecycle::<TrackedActivityRef>::new();
        let release_count = Arc::new(AtomicUsize::new(0));
        let ref_drops = Arc::new(AtomicUsize::new(0));
        let unblock_thread = Arc::new(AtomicBool::new(false));
        let thread_unblock = Arc::clone(&unblock_thread);
        let ref_drops_ref = Arc::clone(&ref_drops);

        lifecycle
            .start(
                DEFAULT_STOP_TIMEOUT,
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_ref,
                    })
                },
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
                |done_tx| {
                    Ok(thread::spawn(move || {
                        while !thread_unblock.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(10));
                        }
                        let _ = done_tx.send(());
                    }))
                },
            )
            .expect("start should succeed");

        let outcome = lifecycle
            .stop(
                Duration::from_millis(40),
                || {},
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("stop should return timeout outcome");

        assert_eq!(outcome, StopOutcome::TimedOut);
        assert!(!outcome.is_clean());
        assert_eq!(release_count.load(Ordering::SeqCst), 0);
        assert_eq!(ref_drops.load(Ordering::SeqCst), 0);

        let restart_result = lifecycle.start(
            Duration::from_millis(40),
            || {
                Ok(TrackedActivityRef {
                    drops: Arc::clone(&ref_drops),
                })
            },
            || {
                release_count.fetch_add(1, Ordering::SeqCst);
            },
            |done_tx| {
                Ok(thread::spawn(move || {
                    let _ = done_tx.send(());
                }))
            },
        );
        assert!(restart_result.is_err());

        let second_stop = lifecycle
            .stop(
                Duration::from_millis(40),
                || {},
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("second stop after timeout should not panic");
        assert_eq!(second_stop, StopOutcome::TimedOut);
        assert_eq!(release_count.load(Ordering::SeqCst), 0);

        unblock_thread.store(true, Ordering::Release);
    }

    #[test]
    fn start_waits_for_in_flight_stop_before_restarting() {
        let lifecycle = Arc::new(ActivityLifecycle::<TrackedActivityRef>::new());
        let release_count = Arc::new(AtomicUsize::new(0));
        let ref_drops = Arc::new(AtomicUsize::new(0));
        let exit_flag = Arc::new(AtomicBool::new(false));

        let thread_exit_flag = Arc::clone(&exit_flag);
        let ref_drops_first = Arc::clone(&ref_drops);
        lifecycle
            .start(
                DEFAULT_STOP_TIMEOUT,
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_first,
                    })
                },
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
                |done_tx| {
                    Ok(thread::spawn(move || {
                        while !thread_exit_flag.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        thread::sleep(Duration::from_millis(40));
                        let _ = done_tx.send(());
                    }))
                },
            )
            .expect("initial start should succeed");

        let lifecycle_stop = Arc::clone(&lifecycle);
        let exit_stop = Arc::clone(&exit_flag);
        let release_stop = Arc::clone(&release_count);
        let stop_thread = thread::spawn(move || {
            lifecycle_stop.stop(
                Duration::from_millis(500),
                || exit_stop.store(true, Ordering::Release),
                || {
                    release_stop.fetch_add(1, Ordering::SeqCst);
                },
            )
        });

        while !exit_flag.load(Ordering::Acquire) {
            thread::sleep(Duration::from_millis(2));
        }

        let second_exit_flag = Arc::new(AtomicBool::new(false));
        let second_thread_exit = Arc::clone(&second_exit_flag);
        let ref_drops_second = Arc::clone(&ref_drops);
        lifecycle
            .start(
                Duration::from_millis(500),
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_second,
                    })
                },
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
                |done_tx| {
                    Ok(thread::spawn(move || {
                        while !second_thread_exit.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        let _ = done_tx.send(());
                    }))
                },
            )
            .expect("start after in-flight stop should succeed");

        assert_eq!(stop_thread.join().unwrap().unwrap(), StopOutcome::Stopped);
        assert_eq!(release_count.load(Ordering::SeqCst), 1);
        assert_eq!(ref_drops.load(Ordering::SeqCst), 1);

        let final_stop = lifecycle
            .stop(
                Duration::from_millis(500),
                || second_exit_flag.store(true, Ordering::Release),
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("final stop should succeed");
        assert_eq!(final_stop, StopOutcome::Stopped);
        assert_eq!(release_count.load(Ordering::SeqCst), 2);
        assert_eq!(ref_drops.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn stop_releases_context_after_render_thread_panic() {
        let lifecycle = ActivityLifecycle::<TrackedActivityRef>::new();
        let release_count = Arc::new(AtomicUsize::new(0));
        let ref_drops = Arc::new(AtomicUsize::new(0));
        let exit_flag = Arc::new(AtomicBool::new(false));

        let thread_exit_flag = Arc::clone(&exit_flag);
        let ref_drops_first = Arc::clone(&ref_drops);
        lifecycle
            .start(
                DEFAULT_STOP_TIMEOUT,
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_first,
                    })
                },
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
                |done_tx| {
                    Ok(thread::spawn(move || {
                        let _done_tx = done_tx;
                        while !thread_exit_flag.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        panic!("simulated OpenXR render thread panic");
                    }))
                },
            )
            .expect("start should succeed");

        let outcome = lifecycle
            .stop(
                Duration::from_millis(500),
                || exit_flag.store(true, Ordering::Release),
                || {
                    release_count.fetch_add(1, Ordering::SeqCst);
                },
            )
            .expect("stop after panic should return outcome");

        assert_eq!(outcome, StopOutcome::StoppedAfterPanic);
        assert!(outcome.is_clean());
        assert_eq!(release_count.load(Ordering::SeqCst), 1);
        assert_eq!(ref_drops.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn lifecycle_is_running_gates_callbacks_across_start_and_stop() {
        let lifecycle = ActivityLifecycle::<TrackedActivityRef>::new();
        let ref_drops = Arc::new(AtomicUsize::new(0));
        let exit_flag = Arc::new(AtomicBool::new(false));

        assert!(!lifecycle.is_running());

        let thread_exit_flag = Arc::clone(&exit_flag);
        let ref_drops_ref = Arc::clone(&ref_drops);
        lifecycle
            .start(
                DEFAULT_STOP_TIMEOUT,
                || {
                    Ok(TrackedActivityRef {
                        drops: ref_drops_ref,
                    })
                },
                || {},
                |done_tx| {
                    Ok(thread::spawn(move || {
                        while !thread_exit_flag.load(Ordering::Acquire) {
                            thread::sleep(Duration::from_millis(5));
                        }
                        let _ = done_tx.send(());
                    }))
                },
            )
            .expect("start should succeed");

        assert!(lifecycle.is_running());

        let outcome = lifecycle
            .stop(
                Duration::from_millis(500),
                || exit_flag.store(true, Ordering::Release),
                || {},
            )
            .expect("stop should succeed");
        assert_eq!(outcome, StopOutcome::Stopped);
        assert!(!lifecycle.is_running());
    }
}
