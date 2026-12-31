use alvr_common::{error, info};
use jni::{
    EnvUnowned,
    objects::{Global, JObject},
};
use std::sync::{
    Mutex, OnceLock,
    atomic::{AtomicBool, Ordering},
};

static ACTIVITY_REF: OnceLock<Global<JObject<'static>>> = OnceLock::new();
static RENDER_THREAD: OnceLock<Mutex<Option<std::thread::JoinHandle<()>>>> = OnceLock::new();
static HUAWEI_EXIT_REQUESTED: AtomicBool = AtomicBool::new(false);

pub fn is_exit_requested() -> bool {
    HUAWEI_EXIT_REQUESTED.load(Ordering::Acquire)
}

pub fn reset_exit_requested() {
    HUAWEI_EXIT_REQUESTED.store(false, Ordering::Release);
}

pub fn request_exit() {
    HUAWEI_EXIT_REQUESTED.store(true, Ordering::Release);
}

pub fn spawn_huawei_rendering_thread(
    native_window: ndk::native_window::NativeWindow,
) -> std::thread::JoinHandle<()> {
    reset_exit_requested();

    std::thread::spawn(move || {
        let context = ndk_context::android_context();
        let vm = unsafe { jni::JavaVM::from_raw(context.vm().cast()) };
        vm.attach_current_thread(|_env| {
            let window_ptr = native_window.ptr().as_ptr().cast();
            super::session::run(window_ptr);
            jni::errors::Result::Ok(())
        })
        .unwrap();
    })
}

fn start(
    env: &mut jni::Env<'_>,
    activity: &JObject<'_>,
    surface: &JObject<'_>,
) -> Result<(), String> {
    if RENDER_THREAD
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?
        .is_some()
    {
        return Ok(());
    }

    let vm = env
        .get_java_vm()
        .map_err(|error| format!("无法取得 Java VM：{error}"))?;
    let activity_ref = env
        .new_global_ref(activity)
        .map_err(|error| format!("无法持有 Huawei Activity：{error}"))?;
    let activity_ptr = activity_ref.as_raw();
    ACTIVITY_REF
        .set(activity_ref)
        .map_err(|_| "Huawei Activity 已经初始化".to_owned())?;

    unsafe {
        ndk_context::initialize_android_context(vm.get_raw().cast(), activity_ptr.cast());
    }

    let native_window = unsafe {
        ndk::native_window::NativeWindow::from_surface(env.get_raw().cast(), surface.as_raw())
    }
    .ok_or_else(|| "无法从 SurfaceHolder 取得 ANativeWindow".to_owned())?;

    let rendering_thread = spawn_huawei_rendering_thread(native_window);
    *RENDER_THREAD
        .get()
        .unwrap()
        .lock()
        .map_err(|_| "无法保存 Huawei 渲染线程状态".to_owned())? = Some(rendering_thread);

    Ok(())
}

fn stop() -> Result<(), String> {
    request_exit();

    let rendering_thread = RENDER_THREAD
        .get_or_init(|| Mutex::new(None))
        .lock()
        .map_err(|_| "无法锁定 Huawei 渲染线程状态".to_owned())?
        .take();

    if let Some(rendering_thread) = rendering_thread {
        rendering_thread
            .join()
            .map_err(|_| "Huawei 渲染线程退出时发生 panic".to_owned())?;
    }

    unsafe { ndk_context::release_android_context() };
    info!("Huawei Java Activity native resources stopped");

    Ok(())
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeStart<'local>(
    mut unowned_env: EnvUnowned<'local>,
    activity: JObject<'local>,
    surface: JObject<'local>,
) {
    alvr_client_core::init_logging();
    let outcome = unowned_env.with_env(|env| -> Result<(), jni::errors::Error> {
        if let Err(error) = start(env, &activity, &surface) {
            error!("Huawei Java Activity startup failed: {error}");
        }
        Ok(())
    });
    if let Err(error) = outcome.resolve::<jni::errors::ThrowRuntimeExAndDefault>() {
        error!("Huawei Java Activity JNI error: {error}");
    }
}

#[unsafe(no_mangle)]
pub extern "system" fn Java_com_lht_huaweivr_alvr_HuaweiVrActivity_nativeStop<'local>(
    _unowned_env: EnvUnowned<'local>,
    _activity: JObject<'local>,
) {
    if let Err(error) = stop() {
        error!("Huawei Java Activity shutdown failed: {error}");
    }
}

pub fn run_android_main(app: android_activity::AndroidApp) {
    use android_activity::{InputStatus, MainEvent, PollEvent};
    use std::time::Duration;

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
