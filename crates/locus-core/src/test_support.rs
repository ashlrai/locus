//! Test-only helpers shared across `locus-core` unit tests.

/// Env var naming the single test a re-executed child process must run.
const ISOLATED_TEST_ENV: &str = "LOCUS_TEST_ISOLATED_CHILD";

/// Run the calling test in a fresh, single-threaded child process.
///
/// Process environment is global: a test that mutates security-relevant env
/// (`LOCUS_HOME`, `LOCUS_CONTROL_CAPABILITY`, trust keys, credential locators)
/// races every other test in the same libtest binary, which run in parallel
/// threads. Such tests call this first:
///
/// ```ignore
/// if !run_in_isolated_process(module_path!(), "my_test") { return; }
/// ```
///
/// In the parent it re-executes the current test binary filtered to exactly
/// this test (with ambient `LOCUS_*` stripped so the child is hermetic),
/// asserts the child ran exactly one test and passed, and returns `false`.
/// In the child it returns `true` and the body runs with the process to itself.
pub(crate) fn run_in_isolated_process(module_path: &str, test_fn: &str) -> bool {
    run_in_isolated_process_with_env(module_path, test_fn, &[])
}

/// [`run_in_isolated_process`], with `env` set in the child from its start
/// (never mutated in this shared test process).
pub(crate) fn run_in_isolated_process_with_env(
    module_path: &str,
    test_fn: &str,
    env: &[(&str, &str)],
) -> bool {
    // libtest names omit the crate segment of `module_path!()`.
    let name = match module_path.split_once("::") {
        Some((_, rest)) => format!("{rest}::{test_fn}"),
        None => test_fn.to_string(),
    };
    if std::env::var(ISOLATED_TEST_ENV).ok().as_deref() == Some(name.as_str()) {
        return true;
    }
    let exe = std::env::current_exe().expect("current test executable");
    let mut cmd = std::process::Command::new(exe);
    cmd.args([name.as_str(), "--exact", "--test-threads=1", "--nocapture"]);
    for (key, _) in std::env::vars_os() {
        if key.to_string_lossy().starts_with("LOCUS_") {
            cmd.env_remove(key);
        }
    }
    cmd.envs(env.iter().copied());
    cmd.env(ISOLATED_TEST_ENV, &name);
    let output = cmd.output().expect("spawn isolated test process");
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        output.status.success(),
        "isolated test {name} failed ({}):\n--- stdout\n{stdout}\n--- stderr\n{stderr}",
        output.status
    );
    // Guard against a filter typo silently running zero tests.
    assert!(
        stdout.contains("test result: ok. 1 passed"),
        "isolated test {name} did not run exactly one test:\n{stdout}"
    );
    false
}

/// Write an executable script via a short-lived `/bin/sh` child so this
/// multi-threaded test process never holds an open writable fd to `path`.
///
/// On Linux, if a sibling test thread calls `fork()`/`clone()` while this
/// thread holds a writable fd to a script, the child inherits that fd until
/// `execve` completes and this thread's immediate `execve(path)` fails with
/// `ETXTBSY` ("Text file busy"). Delegating the write and `chmod` to a reaped
/// child guarantees `i_writecount == 0` before returning.
#[cfg(unix)]
pub(crate) fn write_executable_script(path: &std::path::Path, body: &str, mode: u32) {
    let mode_octal = format!("{mode:o}");
    let status = std::process::Command::new("/bin/sh")
        .args([
            "-c",
            "umask 077 && rm -f -- \"$1\" && printf '%s' \"$2\" > \"$1\" && chmod \"$3\" \"$1\"",
            "sh",
        ])
        .arg(path)
        .arg(body)
        .arg(&mode_octal)
        .stdin(std::process::Stdio::null())
        .status()
        .expect("spawn /bin/sh to write executable test script");
    assert!(
        status.success(),
        "failed to write executable script {}: {status}",
        path.display()
    );
}

/// One-provider GitHub binding (`env:GH_TOKEN`, default policy) shared by unit
/// tests; the account is the alias and the id is `bnd_<alias>`.
pub(crate) fn github_binding(alias: &str, tenant: &str) -> crate::binding::Binding {
    github_binding_with_policy(alias, tenant, crate::binding::Policy::default())
}

/// [`github_binding`] with `dual_control` and `require_approval` on `*.delete*`.
pub(crate) fn dual_control_binding(alias: &str, tenant: &str) -> crate::binding::Binding {
    github_binding_with_policy(
        alias,
        tenant,
        crate::binding::Policy {
            dual_control: vec!["*.delete*".into()],
            require_approval: vec!["*.delete*".into()],
            ..crate::binding::Policy::default()
        },
    )
}

fn github_binding_with_policy(
    alias: &str,
    tenant: &str,
    policy: crate::binding::Policy,
) -> crate::binding::Binding {
    use crate::binding::{Binding, BindingBody, ProviderBinding, Scope};
    Binding::from_body(BindingBody {
        id: format!("bnd_{alias}"),
        alias: alias.into(),
        tenant: tenant.into(),
        principal: None,
        description: None,
        policy,
        providers: vec![ProviderBinding {
            provider: "github".into(),
            account: alias.into(),
            credential_ref: "env:GH_TOKEN".into(),
            scope: Scope::default(),
            upstream: None,
        }],
    })
}
