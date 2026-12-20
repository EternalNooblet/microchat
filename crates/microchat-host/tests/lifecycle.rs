use microchat_api::{
    Role, CAP_CHAT_MESSAGE, METHOD_CHAT_SEND, PERM_MODEL, STATUS_CANCELLED, STATUS_PANIC,
    STATUS_PERMISSION_DENIED,
};
use microchat_host::state::PersistedState;
use microchat_host::{
    ConsentStatus, DeleteOutcome, FsEvent, HostRuntime, Manager, ManagerConfig, ManagerError,
    RuntimeError, RuntimeRequest, SourceStatus,
};
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock};
use std::thread;
use std::time::{Duration, Instant};

static COUNTER: AtomicU64 = AtomicU64::new(0);

fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../..")
        .canonicalize()
        .expect("workspace root")
}

fn fixture_lib(name: &str) -> PathBuf {
    format!(
        "{}{}{}",
        std::env::consts::DLL_PREFIX,
        name,
        std::env::consts::DLL_SUFFIX
    )
    .into()
}

fn plugin_file(stem: &str) -> String {
    format!("{stem}{}", std::env::consts::DLL_SUFFIX)
}

fn fixture_build_dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let root = workspace_root();
        let debug_dir = root.join("target/debug");
        let required = [
            fixture_lib("fixture_echo_v1"),
            fixture_lib("fixture_echo_v2"),
            fixture_lib("fixture_panic_invoke"),
            fixture_lib("fixture_panic_init"),
            fixture_lib("fixture_bad_abi"),
            fixture_lib("fixture_context"),
            fixture_lib("fixture_no_metadata"),
            fixture_lib("fixture_permission_denied"),
            fixture_lib("microchat_echo_chat"),
            fixture_lib("microchat_assistant_chat"),
        ];
        if required.iter().all(|lib| debug_dir.join(lib).is_file()) {
            return debug_dir;
        }
        let build_target = root.join("target/test-fixture-build");
        let cargo = std::env::var("CARGO").unwrap_or_else(|_| "cargo".to_string());
        let mut cmd = Command::new(cargo);
        cmd.arg("build")
            .arg("--offline")
            .arg("--manifest-path")
            .arg(root.join("Cargo.toml"))
            .arg("--target-dir")
            .arg(&build_target);
        for package in [
            "fixture-echo-v1",
            "fixture-echo-v2",
            "fixture-panic-invoke",
            "fixture-panic-init",
            "fixture-bad-abi",
            "fixture-context",
            "fixture-no-metadata",
            "fixture-permission-denied",
            "microchat-plugin-echo-chat",
            "microchat-plugin-assistant-chat",
        ] {
            cmd.arg("-p").arg(package);
        }
        let status = cmd.status().expect("run cargo build for test fixtures");
        assert!(status.success(), "building test fixtures failed");
        build_target.join("debug")
    })
}

fn fixture_path(lib_name: &str) -> PathBuf {
    fixture_build_dir().join(fixture_lib(lib_name))
}

struct TestEnv {
    root: PathBuf,
    plugins: PathBuf,
    data: PathBuf,
}

impl TestEnv {
    fn new(name: &str) -> Self {
        let n = COUNTER.fetch_add(1, Ordering::SeqCst);
        let root = workspace_root()
            .join("target/test-work")
            .join(format!("{name}-{}-{n}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let plugins = root.join("plugins");
        let data = root.join("data");
        fs::create_dir_all(&plugins).unwrap();
        fs::create_dir_all(&data).unwrap();
        Self {
            root,
            plugins,
            data,
        }
    }

    fn config(&self) -> ManagerConfig {
        ManagerConfig::new(&self.plugins, &self.data)
            .with_stable_interval(Duration::ZERO)
            .with_stability_attempts(1)
    }

    fn manager(&self) -> Arc<Manager> {
        Arc::new(Manager::new(self.config()).expect("manager"))
    }

    fn install(&self, lib_name: &str, dest_stem: &str) -> PathBuf {
        let src = fixture_path(lib_name);
        let dest_name = plugin_file(dest_stem);
        let dst = self.plugins.join(&dest_name);
        let tmp = self.plugins.join(format!(".{dest_name}.tmp"));
        fs::copy(&src, &tmp).unwrap();
        fs::rename(&tmp, &dst).unwrap();
        dst
    }
}

impl Drop for TestEnv {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn hash_for(manager: &Manager, identity: &str, version: &str) -> String {
    manager
        .plugin_files()
        .into_iter()
        .find(|f| f.identity == identity && f.version == version)
        .unwrap_or_else(|| panic!("plugin {identity} {version} not discovered"))
        .hash
}

fn wait_until(timeout: Duration, mut pred: impl FnMut() -> bool, what: &str) {
    let start = Instant::now();
    loop {
        if pred() {
            return;
        }
        assert!(start.elapsed() < timeout, "timed out waiting for {what}");
        thread::sleep(Duration::from_millis(5));
    }
}

fn wait_for_log(manager: &Manager, needle: &str, timeout: Duration) {
    wait_until(
        timeout,
        || manager.logs().iter().any(|l| l.message.contains(needle)),
        &format!("log containing {needle:?}"),
    );
}

#[cfg(target_os = "linux")]
fn maps_contains(path: &Path) -> bool {
    let needle = path.to_string_lossy().into_owned();
    fs::read_to_string("/proc/self/maps")
        .map(|maps| maps.lines().any(|line| line.contains(&needle)))
        .unwrap_or(false)
}

#[test]
fn pending_plugin_has_metadata_but_does_not_execute_until_accepted() {
    let env = TestEnv::new("pending_accept");
    let path = env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    let events = manager.scan().unwrap();
    assert!(matches!(
        events.as_slice(),
        [FsEvent::Added { path: p, .. }] if *p == path
    ));

    let files = manager.plugin_files();
    assert_eq!(files.len(), 1);
    let file = &files[0];
    assert_eq!(file.identity, "microchat.fixture.echo");
    assert_eq!(file.version, "1.0.0");
    assert_eq!(file.decision, ConsentStatus::Pending);
    assert_eq!(file.hash.len(), 64);
    assert_eq!(file.provided, CAP_CHAT_MESSAGE);
    assert_eq!(file.requested, 0);
    assert!(!file.active);
    assert!(manager.active_plugins().is_empty());
    assert!(manager.chat_send("hello").is_empty());
    assert!(manager.logs().is_empty(), "nothing executed before consent");
    // Single plugin file: no sidecar metadata or config was created.
    let plugin_entries: Vec<_> = fs::read_dir(&env.plugins).unwrap().collect();
    assert_eq!(plugin_entries.len(), 1);

    manager.accept_hash(&file.hash).unwrap();
    let active = manager.active_plugins();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].version, "1.0.0");
    assert_eq!(active[0].source, SourceStatus::Present);
    let results = manager.chat_send("hello");
    assert_eq!(results.len(), 1);
    assert_eq!(results[0].result.as_ref().unwrap(), b"echo-v1:hello");
    assert!(manager
        .logs()
        .iter()
        .any(|l| l.message.contains("echo-v1 initialized")));

    // Approval is persisted in host data and auto-loads after a restart.
    #[cfg(target_os = "linux")]
    let image_path = env.data.join("images").join(format!(
        "{}{}",
        file.hash,
        std::env::consts::DLL_SUFFIX
    ));
    #[cfg(target_os = "linux")]
    assert!(maps_contains(&image_path));
    drop(manager);
    #[cfg(target_os = "linux")]
    assert!(!maps_contains(&image_path), "unload releases library image");

    let manager2 = env.manager();
    manager2.scan().unwrap();
    let files2 = manager2.plugin_files();
    assert_eq!(files2[0].decision, ConsentStatus::Approved);
    assert_eq!(manager2.active_plugins().len(), 1);
    assert_eq!(
        manager2.chat_send("again")[0].result.as_ref().unwrap(),
        b"echo-v1:again"
    );
}

#[test]
fn denied_plugin_is_remembered_across_restarts_and_can_later_be_accepted() {
    let env = TestEnv::new("deny_accept");
    env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.deny_hash(&hash).unwrap();
    assert!(manager.active_plugins().is_empty());
    assert_eq!(manager.plugin_files()[0].decision, ConsentStatus::Denied);
    assert!(manager.logs().is_empty());
    drop(manager);

    let manager2 = env.manager();
    manager2.scan().unwrap();
    assert_eq!(manager2.plugin_files()[0].decision, ConsentStatus::Denied);
    assert!(manager2.active_plugins().is_empty());
    assert!(manager2.chat_send("no").is_empty());

    manager2.accept_hash(&hash).unwrap();
    assert_eq!(
        manager2.plugin_files()[0].decision,
        ConsentStatus::Approved
    );
    assert_eq!(manager2.active_plugins().len(), 1);
    assert_eq!(
        manager2.chat_send("yes")[0].result.as_ref().unwrap(),
        b"echo-v1:yes"
    );
}

#[test]
fn changed_file_needs_new_decision_and_denied_update_keeps_old_running() {
    let env = TestEnv::new("denied_update");
    env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let old_hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.accept_hash(&old_hash).unwrap();
    assert_eq!(
        manager.chat_send("one")[0].result.as_ref().unwrap(),
        b"echo-v1:one"
    );

    env.install("fixture_echo_v2", "echo");
    let events = manager.scan().unwrap();
    assert!(events.iter().any(|e| matches!(
        e,
        FsEvent::Changed {
            old_hash: old,
            new_hash: new,
            ..
        } if *old == old_hash && new != &old_hash
    )));
    let new_hash = hash_for(&manager, "microchat.fixture.echo", "2.0.0");
    let files = manager.plugin_files();
    let new_file = files
        .iter()
        .find(|f| f.hash == new_hash)
        .expect("new version discovered");
    assert_eq!(new_file.decision, ConsentStatus::Pending);
    assert!(!new_file.active);
    let active = manager.active_plugins();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].version, "1.0.0");
    assert_eq!(active[0].source, SourceStatus::Replaced);
    assert_eq!(
        manager.chat_send("still-old")[0].result.as_ref().unwrap(),
        b"echo-v1:still-old"
    );

    manager.deny_hash(&new_hash).unwrap();
    let new_file = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.hash == new_hash)
        .unwrap();
    assert_eq!(new_file.decision, ConsentStatus::Denied);
    assert_eq!(manager.active_plugins()[0].version, "1.0.0");
    assert_eq!(
        manager.chat_send("old-runs")[0].result.as_ref().unwrap(),
        b"echo-v1:old-runs"
    );
    drop(manager);

    let manager2 = env.manager();
    manager2.scan().unwrap();
    assert!(manager2.active_plugins().is_empty());
    let denied = manager2
        .plugin_files()
        .into_iter()
        .find(|f| f.hash == new_hash)
        .unwrap();
    assert_eq!(denied.decision, ConsentStatus::Denied);
}

#[test]
fn accepted_update_starts_new_drains_inflight_old_and_unloads_old() {
    let env = TestEnv::new("accepted_update");
    env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let old_hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.accept_hash(&old_hash).unwrap();
    #[cfg(target_os = "linux")]
    let old_image = env.data.join("images").join(format!(
        "{}{}",
        old_hash,
        std::env::consts::DLL_SUFFIX
    ));
    #[cfg(target_os = "linux")]
    assert!(maps_contains(&old_image));

    let old_call_manager = manager.clone();
    let old_call = thread::spawn(move || {
        old_call_manager.route_capability(CAP_CHAT_MESSAGE, METHOD_CHAT_SEND, b"delay:1500")
    });
    wait_for_log(&manager, "echo-v1:delay:1500", Duration::from_secs(2));

    env.install("fixture_echo_v2", "echo");
    manager.scan().unwrap();
    let new_hash = hash_for(&manager, "microchat.fixture.echo", "2.0.0");
    #[cfg(target_os = "linux")]
    let new_image = env.data.join("images").join(format!(
        "{}{}",
        new_hash,
        std::env::consts::DLL_SUFFIX
    ));

    let accept_manager = manager.clone();
    let accept_hash = new_hash.clone();
    let accept_thread = thread::spawn(move || accept_manager.accept_hash(&accept_hash));
    wait_until(
        Duration::from_secs(2),
        || {
            manager
                .active_plugins()
                .iter()
                .any(|p| p.version == "2.0.0")
        },
        "new version active while old drains",
    );
    let during_drain = manager.chat_send("during-drain");
    assert_eq!(during_drain.len(), 1);
    assert_eq!(
        during_drain[0].result.as_ref().unwrap(),
        b"echo-v2:during-drain"
    );
    #[cfg(target_os = "linux")]
    assert!(maps_contains(&old_image), "old image still mapped while draining");

    accept_thread.join().unwrap().unwrap();
    let old_results = old_call.join().unwrap();
    assert_eq!(old_results.len(), 1);
    assert_eq!(
        old_results[0].result.as_ref().unwrap(),
        b"echo-v1:delay:1500"
    );
    assert_eq!(
        manager.chat_send("after")[0].result.as_ref().unwrap(),
        b"echo-v2:after"
    );
    #[cfg(target_os = "linux")]
    assert!(!maps_contains(&old_image), "old image unloaded after drain");
    #[cfg(target_os = "linux")]
    assert!(maps_contains(&new_image), "new image loaded");
    let logs = manager.logs();
    assert!(logs.iter().any(|l| l.message.contains("echo-v1 shutdown")));
    assert!(logs.iter().any(|l| l.message.contains("echo-v2 initialized")));
}

#[test]
fn disable_cancels_inflight_work_unloads_and_persists_disabled_state() {
    let env = TestEnv::new("disable_cancel");
    env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.accept_hash(&hash).unwrap();
    #[cfg(target_os = "linux")]
    let image = env.data.join("images").join(format!(
        "{}{}",
        hash,
        std::env::consts::DLL_SUFFIX
    ));
    #[cfg(target_os = "linux")]
    assert!(maps_contains(&image));
    manager.clear_logs();

    let call_manager = manager.clone();
    let call = thread::spawn(move || {
        call_manager.route_capability(CAP_CHAT_MESSAGE, METHOD_CHAT_SEND, b"wait")
    });
    wait_for_log(&manager, "echo-v1:waiting", Duration::from_secs(2));

    manager.disable_identity("microchat.fixture.echo").unwrap();
    let results = call.join().unwrap();
    assert_eq!(results.len(), 1);
    let err = results[0].result.as_ref().unwrap_err();
    assert_eq!(err.status, STATUS_CANCELLED);
    assert!(manager.active_plugins().is_empty());
    #[cfg(target_os = "linux")]
    assert!(!maps_contains(&image));
    assert!(manager.logs().iter().any(|l| l.message.contains("echo-v1 shutdown")));
    let file = &manager.plugin_files()[0];
    assert_eq!(file.decision, ConsentStatus::Approved);
    assert!(file.identity_disabled);
    assert!(!file.active);
    assert!(manager.chat_send("nope").is_empty());
    drop(manager);

    let manager2 = env.manager();
    manager2.scan().unwrap();
    assert!(manager2.active_plugins().is_empty());
    let file = &manager2.plugin_files()[0];
    assert!(file.identity_disabled);
    assert_eq!(file.decision, ConsentStatus::Approved);
    assert!(manager2.logs().is_empty());

    manager2.enable_identity("microchat.fixture.echo").unwrap();
    assert_eq!(manager2.active_plugins().len(), 1);
    assert_eq!(
        manager2.chat_send("back")[0].result.as_ref().unwrap(),
        b"echo-v1:back"
    );
}

#[test]
fn disable_and_delete_verifies_version_ignores_own_event_and_keeps_new_file() {
    let env = TestEnv::new("disable_delete");
    let plugin_path = env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let v1_hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.accept_hash(&v1_hash).unwrap();

    // Normal disable+delete.
    let outcome = manager
        .disable_and_delete("microchat.fixture.echo")
        .unwrap();
    assert_eq!(outcome, DeleteOutcome::Deleted(plugin_path.clone()));
    assert!(!plugin_path.exists());
    assert!(manager.active_plugins().is_empty());
    assert!(manager.plugin_files().is_empty());
    let events = manager.scan().unwrap();
    assert!(
        !events.iter().any(|e| matches!(e, FsEvent::Removed { .. })),
        "host-initiated deletion must not produce a filesystem event"
    );

    // Re-adding the same file does not auto-start while disabled.
    env.install("fixture_echo_v1", "echo");
    let events = manager.scan().unwrap();
    assert!(events.iter().any(|e| matches!(e, FsEvent::Added { .. })));
    let file = &manager.plugin_files()[0];
    assert_eq!(file.decision, ConsentStatus::Approved);
    assert!(file.identity_disabled);
    assert!(!file.active);
    assert!(manager.active_plugins().is_empty());
    manager.enable_identity("microchat.fixture.echo").unwrap();
    assert_eq!(manager.active_plugins()[0].version, "1.0.0");

    // Source missing externally: active stays, menu reports missing, delete unloads.
    fs::remove_file(&plugin_path).unwrap();
    let events = manager.scan().unwrap();
    assert!(events.iter().any(|e| matches!(e, FsEvent::Removed { .. })));
    let active = manager.active_plugins();
    assert_eq!(active.len(), 1);
    assert_eq!(active[0].source, SourceStatus::Missing);
    assert_eq!(
        manager.chat_send("still-loaded")[0].result.as_ref().unwrap(),
        b"echo-v1:still-loaded"
    );
    let outcome = manager
        .disable_and_delete("microchat.fixture.echo")
        .unwrap();
    assert_eq!(outcome, DeleteOutcome::AlreadyMissing(plugin_path.clone()));
    assert!(manager.active_plugins().is_empty());

    // Replaced by a pending newer version: disable+delete must not delete new file.
    env.install("fixture_echo_v1", "echo");
    manager.scan().unwrap();
    manager.enable_identity("microchat.fixture.echo").unwrap();
    assert_eq!(manager.active_plugins()[0].version, "1.0.0");
    env.install("fixture_echo_v2", "echo");
    manager.scan().unwrap();
    let v2_hash = hash_for(&manager, "microchat.fixture.echo", "2.0.0");
    assert_eq!(manager.active_plugins()[0].version, "1.0.0");
    let outcome = manager
        .disable_and_delete("microchat.fixture.echo")
        .unwrap();
    assert_eq!(
        outcome,
        DeleteOutcome::SkippedReplaced {
            path: plugin_path.clone(),
            expected_hash: v1_hash.clone(),
            found_hash: v2_hash.clone(),
        }
    );
    assert!(plugin_path.exists());
    assert!(manager.active_plugins().is_empty());
    let new_file = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.hash == v2_hash)
        .unwrap();
    assert_eq!(new_file.decision, ConsentStatus::Pending);
    assert!(new_file.identity_disabled);

    // Unapproved content still needs consent, and stays disabled until enabled.
    manager.accept_hash(&v2_hash).unwrap();
    assert!(manager.active_plugins().is_empty());
    let accepted = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.hash == v2_hash)
        .unwrap();
    assert_eq!(accepted.decision, ConsentStatus::Approved);
    assert!(accepted.identity_disabled);
    manager.enable_identity("microchat.fixture.echo").unwrap();
    assert_eq!(manager.active_plugins()[0].version, "2.0.0");
    assert_eq!(
        manager.chat_send("v2")[0].result.as_ref().unwrap(),
        b"echo-v2:v2"
    );

    // Deletion failure leaves the plugin disabled and unloaded and is reported.
    fs::remove_file(&plugin_path).unwrap();
    fs::create_dir(&plugin_path).unwrap();
    let outcome = manager
        .disable_and_delete("microchat.fixture.echo")
        .unwrap();
    match outcome {
        DeleteOutcome::DeleteFailed { path, .. } => assert_eq!(path, plugin_path),
        other => panic!("expected delete failure, got {other:?}"),
    }
    assert!(manager.active_plugins().is_empty());
    let _ = fs::remove_dir_all(&plugin_path);
}

#[test]
fn built_in_validation_rejects_bad_files_without_executing_them() {
    let env = TestEnv::new("validation");
    env.install("fixture_echo_v1", "good");
    env.install("fixture_bad_abi", "bad_abi");
    env.install("fixture_no_metadata", "no_meta");
    fs::write(env.plugins.join(plugin_file("fake")), vec![b'x'; 128]).unwrap();
    let full = fs::read(fixture_path("fixture_echo_v1")).unwrap();
    fs::write(env.plugins.join(plugin_file("truncated")), &full[..32]).unwrap();

    let manager = env.manager();
    manager.scan().unwrap();
    let good = manager.plugin_files();
    assert_eq!(good.len(), 1);
    assert_eq!(good[0].identity, "microchat.fixture.echo");
    let invalid = manager.invalid_files();
    assert_eq!(invalid.len(), 4);
    let find_err = |name: &str| {
        invalid
            .iter()
            .find(|i| i.path.ends_with(name))
            .unwrap_or_else(|| panic!("missing invalid entry for {name}"))
            .error
            .clone()
    };
    assert!(find_err(&plugin_file("bad_abi")).contains("999"));
    assert!(find_err(&plugin_file("no_meta")).contains("no embedded plugin metadata"));
    assert!(find_err(&plugin_file("fake")).contains("native"));
    assert!(find_err(&plugin_file("truncated"))
        .to_lowercase()
        .contains("small"));
    assert!(manager.active_plugins().is_empty());
    assert!(manager.logs().is_empty());
    let bad_hash = invalid
        .iter()
        .find(|i| i.path.ends_with(plugin_file("bad_abi")))
        .unwrap()
        .hash
        .clone()
        .unwrap();
    assert!(matches!(
        manager.accept_hash(&bad_hash),
        Err(ManagerError::UnknownHash(_))
    ));
    assert!(manager.active_plugins().is_empty());
}

#[test]
fn panics_are_contained_at_the_abi_boundary() {
    let env = TestEnv::new("panics");
    env.install("fixture_echo_v1", "echo");
    env.install("fixture_panic_invoke", "panic_invoke");
    env.install("fixture_panic_init", "panic_init");
    let manager = env.manager();
    manager.scan().unwrap();
    manager.accept_hash(&hash_for(&manager, "microchat.fixture.echo", "1.0.0")).unwrap();
    manager
        .accept_hash(&hash_for(
            &manager,
            "microchat.fixture.panic-invoke",
            "1.0.0",
        ))
        .unwrap();
    let panic_init_hash = hash_for(&manager, "microchat.fixture.panic-init", "1.0.0");
    let result = manager.accept_hash(&panic_init_hash);
    assert!(matches!(result, Err(ManagerError::LoadFailed(_))));
    let panic_init_view = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.hash == panic_init_hash)
        .unwrap();
    assert!(panic_init_view.load_error.is_some());

    let results = manager.chat_send("boom");
    assert_eq!(results.len(), 2);
    let ok = results
        .iter()
        .find(|r| r.plugin == "microchat.fixture.echo")
        .unwrap();
    assert_eq!(ok.result.as_ref().unwrap(), b"echo-v1:boom");
    let bad = results
        .iter()
        .find(|r| r.plugin == "microchat.fixture.panic-invoke")
        .unwrap();
    let err = bad.result.as_ref().unwrap_err();
    assert_eq!(err.status, STATUS_PANIC);
    // Harness is still alive and routing after both init and invoke panics.
    assert_eq!(manager.active_plugins().len(), 2);
    assert_eq!(
        manager.chat_send("again")
            .iter()
            .find(|r| r.plugin == "microchat.fixture.echo")
            .unwrap()
            .result
            .as_ref()
            .unwrap(),
        b"echo-v1:again"
    );
}

#[test]
fn host_enforces_permissions_and_async_model_capability_works() {
    let env = TestEnv::new("runtime");
    env.install("fixture_permission_denied", "denied");
    env.install("microchat_assistant_chat", "assistant");
    let manager = env.manager();
    manager.scan().unwrap();

    let assistant = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.identity == "microchat.assistant-chat")
        .unwrap();
    assert_eq!(assistant.requested, PERM_MODEL);
    let denied_file = manager
        .plugin_files()
        .into_iter()
        .find(|f| f.identity == "microchat.fixture.permission")
        .unwrap();
    assert_eq!(denied_file.requested, 0);

    manager.accept_hash(&assistant.hash).unwrap();
    manager.accept_hash(&denied_file.hash).unwrap();
    let results = manager.chat_send("hello runtime");
    let denied = results
        .iter()
        .find(|r| r.plugin == "microchat.fixture.permission")
        .unwrap();
    let err = denied.result.as_ref().unwrap_err();
    assert_eq!(err.status, STATUS_PERMISSION_DENIED);
    assert!(manager
        .logs()
        .iter()
        .any(|l| l.message.contains("denied")));

    let assistant_result = results
        .iter()
        .find(|r| r.plugin == "microchat.assistant-chat")
        .unwrap();
    let reply = String::from_utf8(assistant_result.result.as_ref().unwrap().clone()).unwrap();
    assert!(reply.contains("model:local"));
    assert!(reply.contains("hello runtime"));
}

#[test]
fn sample_echo_plugin_works_and_delete_failure_is_reported() {
    let env = TestEnv::new("sample_echo");
    env.install("microchat_echo_chat", "echo_chat");
    let manager = env.manager();
    manager.scan().unwrap();
    let file = manager.plugin_files().into_iter().next().unwrap();
    assert_eq!(file.identity, "microchat.echo-chat");
    assert_eq!(file.decision, ConsentStatus::Pending);
    manager.accept_hash(&file.hash).unwrap();
    let results = manager.chat_send("hi sample");
    assert_eq!(results[0].result.as_ref().unwrap(), b"echo: hi sample");

    // Delete failure path: replace source with a directory so removal fails.
    let source = env.plugins.join(plugin_file("echo_chat"));
    fs::remove_file(&source).unwrap();
    fs::create_dir(&source).unwrap();
    let outcome = manager.disable_and_delete("microchat.echo-chat").unwrap();
    match outcome {
        DeleteOutcome::DeleteFailed { path, .. } => assert_eq!(path, source),
        other => panic!("expected delete failure, got {other:?}"),
    }
    assert!(manager.active_plugins().is_empty());
}

#[test]
fn watcher_automatically_detects_plugins_and_updates_without_restart() {
    let env = TestEnv::new("watcher");
    let manager = env.manager();
    let events = Arc::new(Mutex::new(Vec::<FsEvent>::new()));
    let sink = events.clone();
    let watcher = manager
        .watch(Duration::from_millis(5), move |event| {
            sink.lock().unwrap().push(event);
        })
        .unwrap();

    env.install("fixture_echo_v1", "echo");
    wait_until(
        Duration::from_secs(5),
        || manager.plugin_files().len() == 1,
        "watcher discovers the new plugin",
    );
    wait_until(
        Duration::from_secs(5),
        || {
            events
                .lock()
                .unwrap()
                .iter()
                .any(|e| matches!(e, FsEvent::Added { .. }))
        },
        "watcher emits Added event",
    );
    let old_hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    assert_eq!(manager.plugin_files()[0].decision, ConsentStatus::Pending);
    assert!(manager.active_plugins().is_empty());

    manager.accept_hash(&old_hash).unwrap();
    assert_eq!(manager.active_plugins().len(), 1);
    assert_eq!(
        manager.chat_send("auto")[0].result.as_ref().unwrap(),
        b"echo-v1:auto"
    );

    env.install("fixture_echo_v2", "echo");
    wait_until(
        Duration::from_secs(5),
        || {
            manager
                .plugin_files()
                .iter()
                .any(|f| f.version == "2.0.0")
        },
        "watcher discovers the updated plugin",
    );
    wait_until(
        Duration::from_secs(5),
        || {
            events.lock().unwrap().iter().any(|e| {
                matches!(
                    e,
                    FsEvent::Changed {
                        old_hash: old,
                        new_hash: new,
                        ..
                    } if *old == old_hash && *new != old_hash
                )
            })
        },
        "watcher emits Changed event",
    );
    assert_eq!(manager.active_plugins()[0].version, "1.0.0");
    assert_eq!(
        manager.chat_send("old-stays")[0].result.as_ref().unwrap(),
        b"echo-v1:old-stays"
    );
    drop(watcher);
}

#[test]
fn session_message_routing_passes_context_and_records_history() {
    let env = TestEnv::new("sessions");
    env.install("fixture_context", "context");
    let manager = env.manager();
    manager.scan().unwrap();
    let hash = hash_for(&manager, "microchat.fixture.context", "1.0.0");
    manager.accept_hash(&hash).unwrap();

    let session_id = manager.create_session("test session");
    let results = manager
        .send_session_message(session_id, "hello")
        .unwrap();
    assert_eq!(results.len(), 1);
    let reply = String::from_utf8(results[0].result.as_ref().unwrap().clone()).unwrap();
    let session = manager.session(session_id).unwrap();
    assert_eq!(session.title, "test session");
    assert_eq!(session.messages.len(), 2);
    assert_eq!(session.messages[0].role, Role::User);
    assert_eq!(session.messages[0].content, "hello");
    assert_eq!(session.messages[1].role, Role::Assistant);
    assert_eq!(
        reply,
        format!(
            "session={} message={} invocation=1 input=hello",
            session_id, session.messages[0].id
        )
    );
    assert_eq!(session.messages[1].content, reply);
    assert!(session.messages[1].id > session.messages[0].id);
    assert_eq!(manager.sessions().len(), 1);
    assert!(matches!(
        manager.send_session_message(9999, "x"),
        Err(ManagerError::UnknownSession(9999))
    ));
}

#[test]
fn persisted_state_records_enabled_and_disabled_identities() {
    let env = TestEnv::new("state_enabled");
    env.install("fixture_echo_v1", "echo");
    let manager = env.manager();
    manager.scan().unwrap();
    let hash = hash_for(&manager, "microchat.fixture.echo", "1.0.0");
    manager.accept_hash(&hash).unwrap();

    let state = PersistedState::load(&env.data).unwrap();
    assert!(state.enabled.contains("microchat.fixture.echo"));
    assert!(!state.disabled.contains("microchat.fixture.echo"));

    manager.disable_identity("microchat.fixture.echo").unwrap();
    let state = PersistedState::load(&env.data).unwrap();
    assert!(!state.enabled.contains("microchat.fixture.echo"));
    assert!(state.disabled.contains("microchat.fixture.echo"));

    manager.enable_identity("microchat.fixture.echo").unwrap();
    let state = PersistedState::load(&env.data).unwrap();
    assert!(state.enabled.contains("microchat.fixture.echo"));
    assert!(!state.disabled.contains("microchat.fixture.echo"));
}

struct WaitingRuntime {
    started: (Mutex<bool>, Condvar),
}

impl WaitingRuntime {
    fn new() -> Self {
        Self {
            started: (Mutex::new(false), Condvar::new()),
        }
    }

    fn wait_started(&self) {
        let (lock, cv) = &self.started;
        let mut guard = lock.lock().unwrap();
        while !*guard {
            guard = cv.wait(guard).unwrap();
        }
    }
}

impl HostRuntime for WaitingRuntime {
    fn call(&self, request: RuntimeRequest<'_>) -> Result<Vec<u8>, RuntimeError> {
        {
            let (lock, cv) = &self.started;
            let mut guard = lock.lock().unwrap();
            *guard = true;
            cv.notify_all();
        }
        while !request.cancel.load(Ordering::SeqCst) {
            thread::sleep(Duration::from_millis(2));
        }
        Err(RuntimeError::Cancelled)
    }
}

#[test]
fn disabling_plugin_cancels_pending_async_host_call() {
    let env = TestEnv::new("host_call_cancel");
    env.install("microchat_assistant_chat", "assistant");
    let runtime = Arc::new(WaitingRuntime::new());
    let manager = Arc::new(
        Manager::new(env.config().with_runtime(runtime.clone())).expect("manager"),
    );
    manager.scan().unwrap();
    let hash = hash_for(&manager, "microchat.assistant-chat", env!("CARGO_PKG_VERSION"));
    manager.accept_hash(&hash).unwrap();

    let call_manager = manager.clone();
    let call = thread::spawn(move || call_manager.chat_send("wait for model"));
    runtime.wait_started();

    manager.disable_identity("microchat.assistant-chat").unwrap();
    let results = call.join().unwrap();
    assert_eq!(results.len(), 1);
    let err = results[0].result.as_ref().unwrap_err();
    assert_eq!(err.status, STATUS_CANCELLED);
    assert!(manager.active_plugins().is_empty());
}
