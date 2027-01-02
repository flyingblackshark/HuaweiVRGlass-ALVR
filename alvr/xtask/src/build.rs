use alvr_filesystem::{self as afs, Layout};
use std::{
    env,
    fmt::{self, Display, Formatter},
    fs,
    path::PathBuf,
    vec,
};
use xshell::{Shell, cmd};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Profile {
    Debug,
    Release,
    Distribution,
}

impl Display for Profile {
    fn fmt(&self, f: &mut Formatter<'_>) -> fmt::Result {
        let string = match self {
            Profile::Distribution => "distribution",
            Profile::Release => "release",
            Profile::Debug => "debug",
        };
        write!(f, "{string}")
    }
}

pub fn build_server_lib(profile: Profile, root: Option<String>, reproducible: bool) {
    let sh = Shell::new().unwrap();

    let mut flags = vec![];
    match profile {
        Profile::Distribution => {
            flags.push("--profile");
            flags.push("distribution");
        }
        Profile::Release => flags.push("--release"),
        Profile::Debug => (),
    }
    if reproducible {
        flags.push("--locked");
    }
    let flags_ref = &flags;

    let artifacts_dir = afs::target_dir().join(profile.to_string());

    let build_dir = afs::build_dir().join("alvr_server_core");
    sh.create_dir(&build_dir).unwrap();

    if let Some(root) = root {
        sh.set_var("ALVR_ROOT_DIR", root);
    }

    let _push_guard = sh.push_dir(afs::crate_dir("server_core"));
    cmd!(sh, "cargo build {flags_ref...}").run().unwrap();

    sh.copy_file(
        artifacts_dir.join(afs::dynlib_fname("alvr_server_core")),
        &build_dir,
    )
    .unwrap();

    if cfg!(windows) {
        sh.copy_file(artifacts_dir.join("alvr_server_core.pdb"), &build_dir)
            .unwrap();
    }

    let out = build_dir.join("alvr_server_core.h");
    cmd!(sh, "cbindgen --output {out}").run().unwrap();
}

pub fn build_streamer(
    profile: Profile,
    gpl: bool,
    root: Option<String>,
    reproducible: bool,
    profiling: bool,
    keep_config: bool,
) {
    let sh = Shell::new().unwrap();

    let build_layout = Layout::new(&afs::streamer_build_dir());

    let mut common_flags = vec![];
    match profile {
        Profile::Distribution => {
            common_flags.push("--profile");
            common_flags.push("distribution");
        }
        Profile::Release => common_flags.push("--release"),
        Profile::Debug => (),
    }
    if reproducible {
        common_flags.push("--locked");
    }

    let artifacts_dir = if cfg!(all(windows, target_arch = "aarch64")) {
        // Fix for cross compilation
        const TARGET: &str = "x86_64-pc-windows-msvc";

        common_flags.push("--target");
        common_flags.push(TARGET);

        afs::target_dir().join(TARGET).join(profile.to_string())
    } else {
        afs::target_dir().join(profile.to_string())
    };

    let common_flags_ref = &common_flags;

    let maybe_config = if keep_config {
        fs::read_to_string(build_layout.session()).ok()
    } else {
        None
    };

    sh.remove_path(afs::streamer_build_dir()).ok();
    sh.create_dir(build_layout.openvr_driver_lib_dir()).unwrap();
    sh.create_dir(&build_layout.executables_dir).unwrap();

    if let Some(config) = maybe_config {
        fs::write(build_layout.session(), config).ok();
    }

    if let Some(root) = root {
        sh.set_var("ALVR_ROOT_DIR", root);
    }

    // build server
    {
        let gpl_flag = if gpl {
            vec!["--features", "gpl"]
        } else {
            vec![]
        };

        let profiling_flag = if profiling {
            vec!["--features", "alvr_server_core/trace-performance"]
        } else {
            vec![]
        };

        let _push_guard = sh.push_dir(afs::crate_dir("server_openvr"));
        cmd!(
            sh,
            "cargo build {common_flags_ref...} {gpl_flag...} {profiling_flag...}"
        )
        .run()
        .unwrap();

        sh.copy_file(
            artifacts_dir.join(afs::dynlib_fname("alvr_server_openvr")),
            build_layout.openvr_driver_lib(),
        )
        .unwrap();

        if cfg!(windows) {
            sh.copy_file(
                artifacts_dir.join("alvr_server_openvr.pdb"),
                build_layout
                    .openvr_driver_lib_dir()
                    .join("alvr_server_openvr.pdb"),
            )
            .unwrap();
        }
    }

    // Build dashboard
    {
        let _push_guard = sh.push_dir(afs::crate_dir("dashboard"));
        cmd!(sh, "cargo build {common_flags_ref...}").run().unwrap();

        sh.copy_file(
            artifacts_dir.join(afs::exec_fname("alvr_dashboard")),
            build_layout.dashboard_exe(),
        )
        .unwrap();
    }

    // copy dependencies
    if cfg!(windows) {
        sh.copy_file(
            afs::workspace_dir().join("openvr/bin/win64/openvr_api.dll"),
            build_layout.openvr_driver_lib_dir(),
        )
        .unwrap();

        // copy ffmpeg binaries
        if gpl {
            let bin_dir = &build_layout.openvr_driver_lib_dir();
            sh.create_dir(bin_dir).unwrap();
            for lib_path in sh
                .read_dir(afs::deps_dir().join("windows/ffmpeg/bin"))
                .unwrap()
                .into_iter()
                .filter(|path| path.file_name().unwrap().to_string_lossy().contains(".dll"))
            {
                sh.copy_file(lib_path.clone(), bin_dir).unwrap();
            }
        }

        // copy libvpl.dll
        sh.copy_file(
            afs::deps_dir().join("windows/libvpl/alvr_build/bin/libvpl.dll"),
            build_layout.openvr_driver_lib_dir(),
        )
        .unwrap();
    } else if cfg!(target_os = "linux") {
        // build compositor wrapper
        let _push_guard = sh.push_dir(afs::crate_dir("vrcompositor_wrapper"));
        cmd!(sh, "cargo build {common_flags_ref...}").run().unwrap();
        sh.create_dir(&build_layout.vrcompositor_wrapper_dir)
            .unwrap();
        sh.copy_file(
            artifacts_dir.join("alvr_vrcompositor_wrapper"),
            build_layout.vrcompositor_wrapper(),
        )
        .unwrap();
        sh.copy_file(
            afs::target_dir().join("alvr_drm_lease_shim.so"),
            build_layout.drm_lease_shim(),
        )
        .unwrap();

        // build vulkan layer
        let _push_guard = sh.push_dir(afs::crate_dir("vulkan_layer"));
        cmd!(sh, "cargo build {common_flags_ref...}").run().unwrap();
        sh.create_dir(&build_layout.libraries_dir).unwrap();
        sh.copy_file(
            artifacts_dir.join(afs::dynlib_fname("alvr_vulkan_layer")),
            build_layout.vulkan_layer(),
        )
        .unwrap();

        // copy vulkan layer manifest
        sh.create_dir(&build_layout.vulkan_layer_manifest_dir)
            .unwrap();
        sh.copy_file(
            afs::crate_dir("vulkan_layer").join("layer/alvr_x86_64.json"),
            build_layout.vulkan_layer_manifest(),
        )
        .unwrap();

        sh.copy_file(
            afs::workspace_dir().join("openvr/bin/linux64/libopenvr_api.so"),
            build_layout.openvr_driver_lib_dir(),
        )
        .unwrap();

        let firewall_script = afs::crate_dir("xtask").join("firewall/alvr_fw_config.sh");
        let firewalld = afs::crate_dir("xtask").join("firewall/alvr-firewalld.xml");
        let ufw = afs::crate_dir("xtask").join("firewall/ufw-alvr");

        // copy linux specific firewalls
        sh.copy_file(firewall_script, build_layout.firewall_script())
            .unwrap();
        sh.copy_file(firewalld, build_layout.firewalld_config())
            .unwrap();
        sh.copy_file(ufw, build_layout.ufw_config()).unwrap();
    }

    // copy static resources
    {
        // copy driver manifest
        sh.copy_file(
            afs::crate_dir("xtask").join("resources/driver.vrdrivermanifest"),
            build_layout.openvr_driver_manifest(),
        )
        .unwrap();
    }
}

pub fn build_launcher(profile: Profile, reproducible: bool) {
    let sh = Shell::new().unwrap();

    let mut common_flags = vec![];
    match profile {
        Profile::Distribution => {
            common_flags.push("--profile");
            common_flags.push("distribution");
        }
        Profile::Release => common_flags.push("--release"),
        Profile::Debug => (),
    }
    if reproducible {
        common_flags.push("--locked");
    }
    let common_flags_ref = &common_flags;

    sh.create_dir(afs::launcher_build_dir()).unwrap();

    cmd!(sh, "cargo build -p alvr_launcher {common_flags_ref...}")
        .run()
        .unwrap();

    sh.copy_file(
        afs::target_dir()
            .join(profile.to_string())
            .join(afs::exec_fname("alvr_launcher")),
        afs::launcher_build_exe_path(),
    )
    .unwrap();
}

fn build_android_lib_impl(dir_name: &str, profile: Profile, link_stdcpp: bool, all_targets: bool) {
    let sh = Shell::new().unwrap();

    let mut ndk_flags = vec!["--no-strip", "-p", "28", "-t", "arm64-v8a"];

    if all_targets {
        ndk_flags.extend(["-t", "armeabi-v7a", "-t", "x86_64", "-t", "x86"]);
    }

    let mut rust_flags = vec![];
    match profile {
        Profile::Distribution => {
            rust_flags.push("--profile");
            rust_flags.push("distribution")
        }
        Profile::Release => rust_flags.push("--release"),
        Profile::Debug => (),
    }
    if !link_stdcpp {
        rust_flags.push("--no-default-features");
        rust_flags.push("--features");
        rust_flags.push("graphics");
    }
    let rust_flags_ref = &rust_flags;

    let build_dir = afs::build_dir().join(format!("alvr_{dir_name}"));
    sh.create_dir(&build_dir).unwrap();

    let _push_guard = sh.push_dir(afs::crate_dir(dir_name));
    cmd!(
        sh,
        "cargo ndk {ndk_flags...} -o {build_dir} build {rust_flags_ref...}"
    )
    .run()
    .unwrap();

    let out = build_dir.join(format!("alvr_{dir_name}.h"));
    cmd!(sh, "cbindgen --output {out}").run().unwrap();
}

pub fn build_android_client_core_lib(profile: Profile, link_stdcpp: bool, all_targets: bool) {
    build_android_lib_impl("client_core", profile, link_stdcpp, all_targets)
}

pub fn build_android_client_openxr_lib(profile: Profile, link_stdcpp: bool) {
    build_android_lib_impl("client_openxr", profile, link_stdcpp, false)
}

pub const HUAWEI_ARMV7_RUSTFLAGS_ENV: &str = "CARGO_TARGET_ARMV7_LINUX_ANDROIDEABI_RUSTFLAGS";
pub const DEFAULT_HUAWEI_ARMV7_TARGET_CPU: &str = "cortex-a53";

fn has_target_cpu_flag(rustflags: &str) -> bool {
    let mut tokens = rustflags.split_whitespace();
    while let Some(token) = tokens.next() {
        if token.starts_with("-Ctarget-cpu=") || token.starts_with("--codegen=target-cpu=") {
            return true;
        }
        if matches!(token, "-C" | "--codegen")
            && tokens
                .next()
                .is_some_and(|next| next.starts_with("target-cpu="))
        {
            return true;
        }
    }
    false
}

pub fn resolve_huawei_armv7_rustflags(
    huawei: bool,
    existing_rustflags: Option<&str>,
    target_cpu: Option<&str>,
) -> Option<String> {
    if !huawei {
        return None;
    }

    let existing = existing_rustflags.map(str::trim).filter(|s| !s.is_empty());

    let cpu_to_append = match target_cpu {
        Some(cpu) => Some(cpu),
        None if existing.is_some_and(has_target_cpu_flag) => None,
        None => Some(DEFAULT_HUAWEI_ARMV7_TARGET_CPU),
    };

    match (existing, cpu_to_append) {
        (Some(existing), Some(cpu)) => Some(format!("{existing} -C target-cpu={cpu}")),
        (Some(existing), None) => Some(existing.to_owned()),
        (None, Some(cpu)) => Some(format!("-C target-cpu={cpu}")),
        (None, None) => None,
    }
}

pub fn build_android_client(profile: Profile, huawei: bool, target_cpu: Option<&str>) {
    let sh = Shell::new().unwrap();

    let profile_name = match (profile, huawei) {
        (Profile::Distribution, true) => "distribution-huawei",
        (Profile::Distribution, false) => "distribution",
        (Profile::Release, _) => "release",
        (Profile::Debug, _) => "debug",
    };

    let mut flags = vec![];
    match (profile, huawei) {
        (Profile::Distribution, true) => {
            flags.push("--profile");
            flags.push("distribution-huawei");
        }
        (Profile::Distribution, false) => {
            flags.push("--profile");
            flags.push("distribution");
        }
        (Profile::Release, _) => flags.push("--release"),
        (Profile::Debug, _) => (),
    }
    if huawei {
        flags.push("--target");
        flags.push("armv7-linux-androideabi");
        flags.push("--no-default-features");
    }
    let flags_ref = &flags;

    const ARTIFACT_NAME: &str = "alvr_client_android";

    let target_dir = afs::target_dir();
    let build_dir = afs::build_dir().join(ARTIFACT_NAME);
    sh.create_dir(&build_dir).unwrap();

    // Create debug keystore (signing will be overwritten by CI)
    if env::var(format!(
        "CARGO_APK_{}_KEYSTORE",
        profile_name.to_uppercase().replace('-', "_")
    ))
    .is_err()
        && env::var(format!(
            "CARGO_APK_{}_KEYSTORE",
            profile.to_string().to_uppercase()
        ))
        .is_err()
        && matches!(profile, Profile::Release | Profile::Distribution)
    {
        let keystore_path = build_dir.join("debug.keystore");
        if !keystore_path.exists() {
            let keytool = PathBuf::from(env::var("JAVA_HOME").expect("Env var JAVA_HOME not set"))
                .join("bin")
                .join(afs::exec_fname("keytool"));
            let pass = "alvrclient";

            let other = vec![
                "-genkey",
                "-v",
                "-alias",
                "androiddebugkey",
                "-dname",
                "CN=Android Debug,O=Android,C=US",
                "-keyalg",
                "RSA",
                "-keysize",
                "2048",
                "-validity",
                "10000",
            ];

            cmd!(
                sh,
                "{keytool} -keystore {keystore_path} -storepass {pass} -keypass {pass} {other...}"
            )
            .run()
            .unwrap();
        }
    }

    let _push_guard = sh.push_dir(afs::crate_dir("client_openxr"));
    if huawei {
        // Huawei VR Glass packages a custom 32-bit Activity APK directly from the cdylib;
        // standard cargo-apk does not accept `--target armv7-linux-androideabi`.
        let mut build_cmd = cmd!(sh, "cargo build --target-dir={target_dir} {flags_ref...}");
        if let Some(rustflags) = resolve_huawei_armv7_rustflags(
            huawei,
            env::var(HUAWEI_ARMV7_RUSTFLAGS_ENV).ok().as_deref(),
            target_cpu,
        ) {
            build_cmd = build_cmd.env(HUAWEI_ARMV7_RUSTFLAGS_ENV, rustflags);
        }
        build_cmd.run().unwrap();
        return;
    }

    cmd!(
        sh,
        "cargo apk build --target-dir={target_dir} {flags_ref...}"
    )
    .run()
    .unwrap();

    sh.copy_file(
        afs::target_dir()
            .join(profile_name)
            .join("apk/alvr_client_openxr.apk"),
        build_dir.join(format!("{ARTIFACT_NAME}.apk")),
    )
    .unwrap();
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn huawei_default_sets_cortex_a53() {
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, None, None),
            Some("-C target-cpu=cortex-a53".to_owned())
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some("   "), None),
            Some("-C target-cpu=cortex-a53".to_owned())
        );
    }

    #[test]
    fn huawei_target_cpu_override_sets_requested_cpu() {
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, None, Some("cortex-a55")),
            Some("-C target-cpu=cortex-a55".to_owned())
        );
    }

    #[test]
    fn huawei_merges_existing_flags_without_target_cpu() {
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some("-C link-arg=-Wl,--as-needed"), None),
            Some("-C link-arg=-Wl,--as-needed -C target-cpu=cortex-a53".to_owned())
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(
                true,
                Some("-C link-arg=-Wl,--as-needed"),
                Some("cortex-a55"),
            ),
            Some("-C link-arg=-Wl,--as-needed -C target-cpu=cortex-a55".to_owned())
        );
    }

    #[test]
    fn huawei_preserves_caller_target_cpu_without_duplicate() {
        let existing = "-C target-cpu=cortex-a55 -C link-arg=-Wl,--as-needed";
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some(existing), None),
            Some(existing.to_owned())
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some("-Ctarget-cpu=cortex-a55"), None),
            Some("-Ctarget-cpu=cortex-a55".to_owned())
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some("--codegen target-cpu=cortex-a55"), None),
            Some("--codegen target-cpu=cortex-a55".to_owned())
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(true, Some("--codegen=target-cpu=cortex-a55"), None),
            Some("--codegen=target-cpu=cortex-a55".to_owned())
        );
    }

    #[test]
    fn huawei_explicit_target_cpu_overrides_existing_env() {
        assert_eq!(
            resolve_huawei_armv7_rustflags(
                true,
                Some("-C target-cpu=cortex-a53 -C link-arg=-Wl,--as-needed"),
                Some("cortex-a55"),
            ),
            Some(
                "-C target-cpu=cortex-a53 -C link-arg=-Wl,--as-needed -C target-cpu=cortex-a55"
                    .to_owned()
            )
        );
    }

    #[test]
    fn non_huawei_does_not_inject_rustflags() {
        assert_eq!(resolve_huawei_armv7_rustflags(false, None, None), None);
        assert_eq!(
            resolve_huawei_armv7_rustflags(false, None, Some("cortex-a55")),
            None
        );
        assert_eq!(
            resolve_huawei_armv7_rustflags(false, Some("-C link-arg=-Wl,--as-needed"), None),
            None
        );
    }
}
