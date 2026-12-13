use super::super::create::create_plugin;
use super::super::parse::parse_external_plugin_descriptor;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use super::super::sandboxed_plugin_creation_options::SandboxedPluginCreationOptions;
#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
use super::super::sandboxed_plugin_creation_options::set_default_sandboxed_plugin_creation_options;

use std::sync::{Mutex, MutexGuard, OnceLock};
use tempfile::tempdir;

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
fn sandbox_options_test_lock() -> MutexGuard<'static, ()> {
    static LOCK: OnceLock<Mutex<()>> = OnceLock::new();
    LOCK.get_or_init(|| Mutex::new(())).lock().unwrap()
}

#[cfg(any(target_os = "linux", target_os = "macos", target_os = "windows"))]
#[test]
fn create_plugin_uses_installed_authorized_runtime_sandbox_options() {
    use crate::{
        ExternalPluginWorkerCommand, PluginSandboxGrantStore, PluginSandboxIdentity,
        PluginSandboxLaunchBackend, PluginSandboxNetworkGrant, PluginSandboxPermission,
        PluginSandboxUserGrant,
    };

    let _guard = sandbox_options_test_lock();
    let dir = tempdir().unwrap();
    let plugin_path = dir.path().join("external-test-plugin-default-options.clap");
    let media_path = dir.path().join("Music");
    std::fs::write(&plugin_path, b"stub plugin").unwrap();
    std::fs::create_dir_all(&media_path).unwrap();
    let params = serde_json::json!({
        "path": plugin_path.to_string_lossy(),
        "audio_inputs": 2,
        "audio_outputs": 2,
        "name": "External Default Options Test",
        "vendor": "Test Vendor",
        "id": "com.test.default-options",
        "format": "clap",
        "plugin_trust": "unknown",
        "start_worker": false,
    });
    let descriptor = parse_external_plugin_descriptor(&params).unwrap();
    let mut grants = PluginSandboxGrantStore::default();
    grants.remember(PluginSandboxUserGrant {
        identity: PluginSandboxIdentity::from_descriptor(&descriptor),
        permission: PluginSandboxPermission::Network(PluginSandboxNetworkGrant::AnyOutbound),
    });
    let options = SandboxedPluginCreationOptions::authorized_runtime(
        grants,
        dir.path().join("presets"),
        vec![media_path],
    )
    .with_backend(PluginSandboxLaunchBackend::MacosAppSandboxHelper)
    .with_launcher(Some(ExternalPluginWorkerCommand::new(
        "/tmp/sotf-sandbox-helper",
    )));
    set_default_sandboxed_plugin_creation_options(Some(options));

    let plugin = create_plugin("external", &params, 2, 48_000).unwrap();

    assert_eq!(plugin.input_channels(), 2);
    assert_eq!(plugin.output_channels(), 2);
    set_default_sandboxed_plugin_creation_options(None);
}

#[test]
fn create_matrix_plugin_rejects_short_and_oversized_matrix_when_resizing() {
    // Short matrix payload (1 element for declared 2x2) resized to 4ch must return Err, not panic OOB.
    let short_params = serde_json::json!({
        "input_channels": 2,
        "output_channels": 2,
        "matrix": [1.0],
    });
    let short_err = create_plugin("matrix", &short_params, 4, 48_000)
        .err()
        .expect("short matrix payload must be rejected");
    assert!(
        short_err.contains('4') || short_err.contains("mismatch") || short_err.contains("entries"),
        "unexpected short matrix error: {short_err}"
    );

    // Oversized matrix payload (5 elements for declared 2x2) resized to 4ch must return Err, not silently truncate.
    let oversized_params = serde_json::json!({
        "input_channels": 2,
        "output_channels": 2,
        "matrix": [1.0, 0.0, 0.0, 1.0, 0.5],
    });
    let oversized_err = create_plugin("matrix", &oversized_params, 4, 48_000)
        .err()
        .expect("oversized matrix payload must be rejected");
    assert!(
        oversized_err.contains('4')
            || oversized_err.contains("mismatch")
            || oversized_err.contains("entries"),
        "unexpected oversized matrix error: {oversized_err}"
    );
}
