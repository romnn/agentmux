//! The real launcher on Windows, against real processes: what `launcher.rs`, which drives shell
//! scripts, cannot say about consoles.

#![cfg(windows)]

use std::time::{Duration, Instant};

use agentmux::delegate::{Billing, Invocation};
use agentmux::launch::{LaunchInput, LaunchSpec, Launcher as _, ProcessLauncher};
use googletest::prelude::*;

/// A console program that a launched process starts opens no window on the user's desktop.
///
/// The command interpreter stands in for a supervisor or driver, and what it starts for the CLI:
/// Windows opens a console with a window for a program whose parent has no console at all.
#[gtest]
fn what_a_launched_process_starts_has_no_window() -> Result<()> {
    let dir = tempfile::tempdir().or_fail()?;
    let question = dir.path().join("question.md");
    std::fs::write(&question, "q").or_fail()?;
    // Prints the handle of the console's window, which is 0 for a console without one.
    let script = dir.path().join("window.ps1");
    std::fs::write(
        &script,
        indoc::indoc! {r#"
            $native = Add-Type -Name Native -PassThru -MemberDefinition @'
            [DllImport("kernel32.dll")] public static extern IntPtr GetConsoleWindow();
            '@
            $native::GetConsoleWindow().ToInt64()
        "#},
    )
    .or_fail()?;
    let started_by_the_interpreter = [
        "/c",
        "powershell",
        "-NoProfile",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        &script.to_string_lossy(),
    ]
    .map(ToOwned::to_owned);
    let invocation = Invocation::for_launcher_test(
        "cmd",
        started_by_the_interpreter.to_vec(),
        // PowerShell 7, which CI's steps run in, names its own modules there, which this
        // Windows PowerShell cannot load.
        std::env::vars()
            .filter(|(name, _)| !name.eq_ignore_ascii_case("PSModulePath"))
            .collect(),
        Billing::Subscription,
    );
    let (printed, complained) = (dir.path().join("printed"), dir.path().join("complained"));
    let launcher = ProcessLauncher::new();
    let launched = launcher
        .launch(&LaunchSpec {
            invocation: &invocation,
            cwd: dir.path(),
            input: LaunchInput::Question(&question),
            events: &printed,
            stderr: &complained,
        })
        .or_fail()?;

    let deadline = Instant::now() + Duration::from_secs(60);
    while launcher.reap(launched).is_none() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    let printed = std::fs::read_to_string(printed).or_fail()?;
    let complained = std::fs::read_to_string(complained).or_fail()?;
    assert_that!(printed.trim(), eq("0"), "{complained}");
    Ok(())
}
