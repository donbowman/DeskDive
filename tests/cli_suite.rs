use std::process::Command;

const BIN: &str = env!("CARGO_BIN_EXE_deskdive");

#[test]
fn help_describes_all_four_commands_and_their_options() {
    for (args, options) in [
        (
            vec!["--help"],
            vec!["run", "doctor", "bench", "mcp", "--hud-top-offset"],
        ),
        (
            vec!["run", "--help"],
            vec!["--config", "--prompt", "--text-only", "--headless"],
        ),
        (vec!["doctor", "--help"], vec!["--config", "--json"]),
        (
            vec!["bench", "--help"],
            vec!["--config", "--output", "--json"],
        ),
        (
            vec!["mcp", "--help"],
            vec!["--config", "--print-config", "--headless"],
        ),
    ] {
        let output = Command::new(BIN).args(&args).output().unwrap();
        assert!(output.status.success());
        let help = String::from_utf8(output.stdout).unwrap();
        let (usage, examples) = help.split_once("EXAMPLES").expect("missing examples");
        assert!(
            (2..=3).contains(
                &examples
                    .lines()
                    .filter(|s| s.trim().starts_with("deskdive "))
                    .count()
            )
        );
        assert!(help.contains("https://lymvista.github.io/DeskDive/"));
        assert!(!help.contains("--demo"));
        for option in options {
            assert!(usage.contains(option), "Missing {option} in {args:?}");
        }
    }
}

#[test]
fn printed_mcp_config_preserves_headless_without_starting_a_session() {
    let output = Command::new(BIN)
        .args(["mcp", "--headless", "--print-config"])
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env("DESKDIVE_SESSION", "invalid")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(output.stderr.is_empty());
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        config["mcp"]["servers"]["deskdive"]["command"],
        serde_json::json!([std::fs::canonicalize(BIN).unwrap(), "mcp", "--headless"])
    );
}

#[test]
fn mcp_config_preserves_arguments_and_never_opens_the_host() {
    let dir = tempfile::tempdir().unwrap();
    let exe = dir
        .path()
        .join(format!("Desk Dive{}", std::env::consts::EXE_SUFFIX));
    std::fs::copy(BIN, &exe).unwrap();
    let config = dir.path().join("custom profile.toml");
    let output = Command::new(&exe)
        .args(["mcp", "--print-config", "--config"])
        .arg(&config)
        .env("HOME", dir.path())
        .env("USERPROFILE", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env("ANTHROPIC_BASE_URL", "https://private.invalid")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.is_empty());
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        result,
        serde_json::json!({"mcp":{"servers":{"deskdive":{
            "type":"local","command":[exe.canonicalize().unwrap(), "mcp", "--config", config]
        }}}})
    );
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}

#[test]
fn printed_mcp_config_keeps_the_screenshot_directory() {
    let dir = tempfile::tempdir().unwrap();
    let shots = dir.path().join("shots");
    let output = Command::new(BIN)
        .args(["--screenshot-dir"])
        .arg(&shots)
        .args(["mcp", "--print-config"])
        .env("HOME", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let command: Vec<String> =
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap();
    assert_eq!(
        command[1..],
        ["mcp", "--screenshot-dir", shots.to_str().unwrap()]
    );
}

#[test]
fn printed_mcp_config_keeps_the_hud_top_offset() {
    let dir = tempfile::tempdir().unwrap();
    let output = Command::new(BIN)
        .args(["--hud-top-offset", "72", "mcp", "--print-config"])
        .env("HOME", dir.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    let command: Vec<String> =
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap();
    assert_eq!(command[1..], ["mcp", "--hud-top-offset", "72"]);
}

/// The MCP client starts the server later, from its own environment. What was
/// chosen when the config was printed has to be in the command it prints.
#[cfg(target_os = "linux")]
#[test]
fn printed_mcp_config_keeps_the_chosen_session_and_refuses_to_forget() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("models.toml");
    let print = |args: &[&str]| {
        Command::new(BIN)
            .args(["mcp", "--print-config"])
            .args(args)
            .env("HOME", dir.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .output()
            .unwrap()
    };
    let command = |output: &std::process::Output| -> Vec<String> {
        let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        serde_json::from_value(config["mcp"]["servers"]["deskdive"]["command"].clone()).unwrap()
    };
    // Spelled loosely, stored plainly, and before `--config`.
    for (given, stored) in [("WL", "wayland"), ("x11", "x11")] {
        let output = print(&["--session", given]);
        assert_eq!(output.status.code(), Some(0));
        assert_eq!(command(&output)[1..], ["mcp", "--session", stored]);
    }
    let output = print(&["--session", "wayland", "--config", config.to_str().unwrap()]);
    assert_eq!(
        command(&output)[1..],
        [
            "mcp",
            "--session",
            "wayland",
            "--config",
            config.to_str().unwrap()
        ]
    );
    // Without a choice there is nothing to carry.
    assert_eq!(command(&print(&[]))[1..], ["mcp"]);

    // Forgetting is an action, and printing does not perform it.
    let saved = dir.path().join(".config/deskdive/session");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, "wayland\n").unwrap();
    let output = print(&["--forget-session"]);
    assert_eq!(output.status.code(), Some(1));
    assert!(output.stdout.is_empty());
    assert!(
        String::from_utf8_lossy(&output.stderr).contains("--forget-session"),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(saved.exists(), "it must not forget anything either");
}

#[test]
fn usage_and_runtime_errors_have_distinct_exit_codes() {
    let usage = Command::new(BIN).arg("bench").output().unwrap();
    assert_eq!(usage.status.code(), Some(2));
    assert!(usage.stdout.is_empty());
    let failure = Command::new(BIN)
        .args(["bench", "--output", "ignored", "--config", "absent.toml"])
        .output()
        .unwrap();
    assert_eq!(failure.status.code(), Some(1));
    assert!(failure.stdout.is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_probes_endpoint_and_credentials_even_without_a_display() {
    let home = tempfile::tempdir().unwrap();
    let dir = home.path().join(".config/deskdive");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("env"), "export CUSTOM_TEST_KEY='file-sentinel'\n").unwrap();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = dir.join("models.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[routing]
speech = "disabled"
brain = "local"
motor = "direct"
verify = "os"
[profiles.local]
adapter = "openai-compat"
api_key_env = "CUSTOM_TEST_KEY"
endpoint = "http://{}/v1/private-path"
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let output = Command::new(BIN)
        .args(["doctor", "--config"])
        .arg(config)
        .env("HOME", home.path())
        .env("USERPROFILE", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("CUSTOM_TEST_KEY")
        .env("DEEPSEEK_API_KEY", "shell-sentinel")
        .env_remove("GEMINI_API_KEY")
        .output()
        .unwrap();
    assert!(output.status.success());
    let report = String::from_utf8(output.stdout).unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(!report.contains('\x1b'));
    let lines: Vec<_> = report.lines().collect();
    for pair in lines.windows(2) {
        if pair[0].starts_with("[missing]") || pair[0].starts_with("[failed]") {
            assert!(
                pair[1].trim().starts_with("Fix: "),
                "no fix under {}",
                pair[0]
            );
        }
    }
    for name in [
        "DISPLAY",
        "arecord",
        "aplay",
        "engine/dexter/.venv",
        "engine/vlx/.venv",
        "nvidia-smi",
        "DEEPSEEK_API_KEY present",
        "CUSTOM_TEST_KEY present",
        "GEMINI_API_KEY missing",
        "TCP reachable",
    ] {
        assert!(report.contains(name), "Missing {name}");
    }
    for value in ["file-sentinel", "shell-sentinel", "private-path"] {
        assert!(!report.contains(value) && !stderr.contains(value));
    }
    listener.set_nonblocking(true).unwrap();
    assert!(listener.accept().is_ok());
}

#[cfg(target_os = "linux")]
#[test]
fn json_doctor_keeps_machine_output_clean_and_suggests_single_line_fixes() {
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("offline.toml");
    std::fs::write(
        &file,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let output = Command::new(BIN)
        .args(["doctor", "--json", "--config"])
        .arg(file)
        .env("HOME", home.path())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env("DEEPSEEK_API_KEY", "private-sentinel")
        .env_remove("GEMINI_API_KEY")
        .env("RUST_LOG", "trace")
        .env("NO_COLOR", "1")
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    for stream in [&output.stdout, &output.stderr] {
        assert!(!String::from_utf8_lossy(stream).contains("private-sentinel"));
        assert!(!stream.contains(&0x1b));
    }
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["status"], "issues");
    let checks = result["checks"].as_array().unwrap();
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "DISPLAY" && c["ok"] == false)
    );
    assert!(
        checks
            .iter()
            .any(|c| c["name"] == "DEEPSEEK_API_KEY" && c["ok"] == true)
    );
    let suggestions = result["next_steps"].as_array().unwrap();
    for check in checks {
        assert!(check["name"].is_string() && check["detail"].is_string());
        if check["ok"].as_bool().unwrap() {
            assert!(check["fix"].is_null());
        } else {
            let fix = check["fix"].as_str().unwrap();
            assert!(!fix.is_empty() && !fix.contains(['\n', '\r']));
            assert!(suggestions.contains(&check["fix"]));
        }
    }
}

/// A doctor run in a throwaway home with the given display environment.
#[cfg(target_os = "linux")]
fn doctor_with(home: &std::path::Path, env: &[(&str, &str)], extra: &[&str]) -> serde_json::Value {
    let file = home.join("offline.toml");
    std::fs::write(
        &file,
        "[routing]\nspeech='disabled'\nbrain='disabled'\nmotor='direct'\nverify='os'\n",
    )
    .unwrap();
    let mut command = Command::new(BIN);
    command
        .args(["doctor", "--json", "--config"])
        .arg(file)
        .args(extra)
        .env("HOME", home)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE")
        .env_remove("XDG_CURRENT_DESKTOP")
        .env_remove("XDG_DATA_HOME")
        .env("XDG_DATA_DIRS", home.join("data-dirs"))
        .env_remove("DBUS_SESSION_BUS_ADDRESS")
        .env_remove("DESKTOP_SESSION")
        .env_remove("KDE_FULL_SESSION")
        .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
        .env_remove("SWAYSOCK")
        .env_remove("WAYLAND_SOCKET")
        .env_remove("GEMINI_API_KEY")
        .env_remove("DEEPSEEK_API_KEY");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = command.output().unwrap();
    serde_json::from_slice(&output.stdout).unwrap_or_else(|e| {
        panic!("{e}: {}", String::from_utf8_lossy(&output.stderr));
    })
}

#[cfg(target_os = "linux")]
fn check<'a>(report: &'a serde_json::Value, name: &str) -> &'a serde_json::Value {
    report["checks"]
        .as_array()
        .unwrap()
        .iter()
        .find(|c| c["name"] == name)
        .unwrap_or_else(|| panic!("no {name} check in {report}"))
}

#[cfg(target_os = "linux")]
#[test]
fn doctor_explains_a_display_that_is_set_but_dead() {
    let home = tempfile::tempdir().unwrap();
    let report = doctor_with(
        home.path(),
        &[("WAYLAND_DISPLAY", "/nonexistent/wayland-9")],
        &[],
    );
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], false);
    let detail = session["detail"].as_str().unwrap();
    assert!(
        detail.contains("WAYLAND_DISPLAY=/nonexistent/wayland-9"),
        "{detail}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn a_mistyped_session_override_is_reported_not_ignored_and_never_hangs() {
    let home = tempfile::tempdir().unwrap();
    let report = doctor_with(home.path(), &[("DESKDIVE_SESSION", "mir")], &[]);
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], false);
    assert!(session["detail"].as_str().unwrap().contains("'mir'"));
    assert!(session["fix"].as_str().unwrap().contains("--session"));

    // Without a terminal the CLI must fail with instructions rather than prompt.
    let output = Command::new(BIN)
        .args(["run", "--text-only"])
        .env("HOME", home.path())
        .env("DESKDIVE_SESSION", "mir")
        .stdin(std::process::Stdio::null())
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(
        stderr.contains("'mir'") && stderr.contains("--session wayland"),
        "{stderr}"
    );
}

#[cfg(target_os = "linux")]
#[test]
fn the_session_flag_overrides_detection_and_forgetting_removes_the_saved_choice() {
    let home = tempfile::tempdir().unwrap();
    let saved = home.path().join(".config/deskdive/session");
    std::fs::create_dir_all(saved.parent().unwrap()).unwrap();
    std::fs::write(&saved, "wayland\n").unwrap();

    // Forcing X11 with no X server reports X11 problems, not Wayland ones.
    let report = doctor_with(
        home.path(),
        &[("DISPLAY", ":99")],
        &["--session", "x11", "--forget-session"],
    );
    assert!(
        !saved.exists(),
        "--forget-session must delete the saved choice"
    );
    let session = check(&report, "Display session");
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("X11, chosen with --session")
    );
}

/// A Wayland socket that accepts connections, so detection sees a compositor.
#[cfg(target_os = "linux")]
struct FakeWayland {
    dir: tempfile::TempDir,
    _listener: std::os::unix::net::UnixListener,
}

#[cfg(target_os = "linux")]
fn fake_wayland() -> FakeWayland {
    let dir = tempfile::tempdir().unwrap();
    let listener = std::os::unix::net::UnixListener::bind(dir.path().join("wayland-test")).unwrap();
    FakeWayland {
        dir,
        _listener: listener,
    }
}

/// Hyprland, GNOME and KDE all export `DISPLAY` for XWayland beside their own socket.
#[cfg(target_os = "linux")]
fn doctor_on_wayland_with_xwayland(extra: &[&str]) -> Option<serde_json::Value> {
    let (display, _) = isolated_display()?;
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let xwayland = format!(":{}", display.number);
    // Nothing on PATH, so `grim` is absent and the result does not depend on
    // whether the machine running the tests has it (or a compositor to talk to).
    let no_tools = tempfile::tempdir().unwrap();
    let path = no_tools.path().to_str().unwrap().to_string();
    Some(doctor_with(
        home.path(),
        &[
            ("PATH", &path),
            ("XDG_RUNTIME_DIR", &runtime),
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("DISPLAY", &xwayland),
        ],
        extra,
    ))
}

#[cfg(target_os = "linux")]
#[test]
fn a_wayland_desktop_with_xwayland_is_reported_as_wayland_but_still_driven_through_x11() {
    let Some(report) = doctor_on_wayland_with_xwayland(&[]) else {
        return;
    };
    let session = check(&report, "Display session");
    assert_eq!(session["ok"], true);
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("Wayland, detected")
    );
    // The behavior before sessions were detected: XWayland is the backend,
    // with or without the wayland feature.
    let control = check(&report, "Display control");
    assert_eq!(control["ok"], true);
    assert!(control["detail"].as_str().unwrap().contains("XWayland"));
    assert_eq!(check(&report, "DISPLAY")["ok"], true);
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "Wayland capture")
    );
}

#[cfg(target_os = "linux")]
#[test]
fn choosing_wayland_selects_the_native_path_even_beside_xwayland() {
    let Some(report) = doctor_on_wayland_with_xwayland(&["--session", "wayland"]) else {
        return;
    };
    let session = check(&report, "Display session");
    assert!(
        session["detail"]
            .as_str()
            .unwrap()
            .starts_with("Wayland, chosen with --session")
    );
    assert!(
        report["checks"]
            .as_array()
            .unwrap()
            .iter()
            .all(|c| c["name"] != "Display control" && c["name"] != "DISPLAY")
    );
    if cfg!(feature = "wayland") {
        // The native path was taken, and it says what is missing.
        let capture = check(&report, "Wayland capture");
        assert_eq!(capture["ok"], false);
        assert!(capture["detail"].as_str().unwrap().contains("grim"));
    } else {
        let support = check(&report, "Wayland support");
        assert_eq!(support["ok"], false);
        assert!(
            support["detail"]
                .as_str()
                .unwrap()
                .contains("--features wayland")
        );
    }
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[test]
fn kde_wayland_doctor_asks_for_spectacle_instead_of_grim() {
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let no_tools = tempfile::tempdir().unwrap();
    let path = no_tools.path().to_str().unwrap().to_string();
    let report = doctor_with(
        home.path(),
        &[
            ("PATH", &path),
            ("XDG_RUNTIME_DIR", &runtime),
            ("WAYLAND_DISPLAY", "wayland-test"),
            ("XDG_SESSION_TYPE", "wayland"),
            ("XDG_CURRENT_DESKTOP", "KDE"),
        ],
        &["--session", "wayland"],
    );
    let capture = check(&report, "Wayland capture");
    assert_eq!(capture["ok"], false);
    let detail = capture["detail"].as_str().unwrap();
    assert!(
        detail.contains("spectacle") && !detail.contains("grim"),
        "{detail}"
    );
    let entry = check(&report, "KWin desktop entry");
    assert_eq!(entry["ok"], false);
    assert_eq!(entry["fix"], "deskdive register");
    // Diagnostics are read-only and never create or update the desktop entry.
    assert!(
        !home
            .path()
            .join(".local/share/applications/deskdive.desktop")
            .exists()
    );
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[test]
fn register_command_writes_merges_and_requires_overwrite() {
    use std::os::unix::fs::PermissionsExt;

    let home = tempfile::tempdir().unwrap();
    let bin = tempfile::tempdir().unwrap();
    let kbuild = bin.path().join("kbuildsycoca6");
    std::fs::write(&kbuild, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&kbuild, std::fs::Permissions::from_mode(0o755)).unwrap();
    let data = home.path().join("data");
    let run = |args: &[&str]| {
        Command::new(BIN)
            .args(args)
            .env("HOME", home.path())
            .env("XDG_DATA_HOME", &data)
            .env("PATH", bin.path())
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .output()
            .unwrap()
    };
    let entry = data.join("applications/deskdive.desktop");
    let exe = std::fs::canonicalize(BIN).unwrap();
    let quoted = format!("\"{}\"", exe.display());

    let first = run(&["register"]);
    assert!(first.status.success(), "{first:?}");
    let content = std::fs::read_to_string(&entry).unwrap();
    assert!(content.contains("Type=Application\n"), "{content}");
    assert!(content.contains("Name=DeskDive\n"), "{content}");
    assert!(content.contains("NoDisplay=true\n"), "{content}");
    assert!(content.contains(&format!("Exec={quoted}\n")), "{content}");
    assert!(
        content.contains("X-KDE-DBUS-Restricted-Interfaces=org.kde.KWin.ScreenShot2\n"),
        "{content}"
    );
    assert!(
        content.contains("X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"),
        "{content}"
    );

    // Existing entries are protected unless the user explicitly overwrites them.
    let refused = run(&["register"]);
    assert!(!refused.status.success());
    let stderr = String::from_utf8_lossy(&refused.stderr);
    assert!(stderr.contains("--overwrite"), "{stderr}");
    assert_eq!(std::fs::read_to_string(&entry).unwrap(), content);

    // Updating preserves user keys, a matching Exec and other KDE interfaces.
    let existing = format!(
        "[Desktop Entry]\nType=Application\nName=Custom DeskDive\nIcon=custom\nExec={quoted} --profile work\nX-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot\nX-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"
    );
    std::fs::write(&entry, &existing).unwrap();
    let updated = run(&["register", "--overwrite"]);
    assert!(updated.status.success(), "{updated:?}");
    let content = std::fs::read_to_string(&entry).unwrap();
    assert!(content.contains("Name=Custom DeskDive\n"), "{content}");
    assert!(content.contains("Icon=custom\n"), "{content}");
    assert!(
        content.contains(&format!("Exec={quoted} --profile work\n")),
        "{content}"
    );
    assert!(
        content.contains(
            "X-KDE-DBUS-Restricted-Interfaces=org.kde.kwin.Screenshot,org.kde.KWin.ScreenShot2\n"
        ),
        "{content}"
    );
    assert!(
        content.contains("X-KDE-Wayland-Interfaces=org_kde_kwin_fake_input\n"),
        "{content}"
    );
}

#[cfg(all(target_os = "linux", feature = "wayland"))]
#[test]
fn register_input_beacon_user_mode_installs_without_root() {
    use std::os::unix::fs::PermissionsExt;

    let root = tempfile::tempdir().unwrap();
    let home = root.path().join("home");
    let bin = root.path().join("bin");
    let path = root.path().join("path");
    std::fs::create_dir_all(&home).unwrap();
    std::fs::create_dir_all(&bin).unwrap();
    std::fs::create_dir_all(&path).unwrap();
    let exe = bin.join("deskdive");
    std::fs::copy(BIN, &exe).unwrap();
    let beacon = bin.join("deskdive-input-beacon");
    std::fs::write(&beacon, b"beacon binary fixture").unwrap();
    std::fs::set_permissions(&beacon, std::fs::Permissions::from_mode(0o755)).unwrap();

    let calls = root.path().join("systemctl.calls");
    let systemctl = path.join("systemctl");
    std::fs::write(
        &systemctl,
        format!(
            r#"#!/bin/sh
printf '%s\n' "$*" >> '{}'
exit 0
"#,
            calls.display()
        ),
    )
    .unwrap();
    std::fs::set_permissions(&systemctl, std::fs::Permissions::from_mode(0o755)).unwrap();
    let kbuild = path.join("kbuildsycoca6");
    std::fs::write(&kbuild, "#!/bin/sh\nexit 0\n").unwrap();
    std::fs::set_permissions(&kbuild, std::fs::Permissions::from_mode(0o755)).unwrap();

    let run = |args: &[&str]| {
        Command::new(&exe)
            .args(args)
            .env("HOME", &home)
            .env("XDG_RUNTIME_DIR", home.join("run"))
            .env("XDG_DATA_HOME", home.join(".local/share"))
            .env("PATH", &path)
            .env_remove("DISPLAY")
            .env_remove("WAYLAND_DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .output()
            .unwrap()
    };

    let missing = run(&["register", "--no-root"]);
    assert!(!missing.status.success(), "{missing:?}");

    let output = run(&["register", "--input-beacon", "--no-root"]);
    assert!(
        output.status.success(),
        "stdout: {}
stderr: {}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(stdout.contains("Installed input beacon at"), "{stdout}");
    let installed = home.join(".local/libexec/deskdive-input-beacon");
    assert_eq!(std::fs::read(&installed).unwrap(), b"beacon binary fixture");
    let unit = home.join(".config/systemd/user/deskdive-input-beacon.service");
    let content = std::fs::read_to_string(&unit).unwrap();
    assert!(
        content.contains(
            "ExecStart=%h/.local/libexec/deskdive-input-beacon --socket %t/deskdive/beacon.sock"
        ),
        "{content}"
    );
    assert!(!content.contains("DynamicUser"), "{content}");
    assert!(!content.contains("AmbientCapabilities"), "{content}");
    let calls = std::fs::read_to_string(&calls).unwrap();
    assert!(calls.contains("--user daemon-reload"), "{calls}");
    assert!(
        calls.contains("--user enable deskdive-input-beacon.service"),
        "{calls}"
    );
    assert!(
        calls.contains("--user restart deskdive-input-beacon.service"),
        "{calls}"
    );
    assert!(
        !home
            .join(".local/share/applications/deskdive.desktop")
            .exists(),
        "beacon installation must not write a KDE desktop entry"
    );
}

/// Runs `deskdive <args>` on a real pseudo-terminal, so stdin and stderr are
/// terminals. None when `script` (util-linux) is not installed.
#[cfg(target_os = "linux")]
fn on_a_terminal(args: &str, env: &[(&str, &str)]) -> Option<String> {
    use std::process::Stdio;
    let mut command = Command::new("script");
    command
        .args(["-qefc", &format!("'{BIN}' {args}"), "/dev/null"])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE");
    for (key, value) in env {
        command.env(key, value);
    }
    let output = match command.output() {
        Ok(output) => output,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("{e}"),
    };
    Some(format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    ))
}

/// Before sessions were detected, `mcp` and `run --headless` started on any
/// desktop where `DISPLAY` was unset, Wayland-only ones included, and offered
/// their tools without desktop actions. A build that cannot drive the desktop
/// must not turn that into a startup failure.
#[cfg(all(target_os = "linux", not(feature = "wayland")))]
#[test]
fn mcp_still_starts_on_a_wayland_only_desktop_in_a_build_without_wayland() {
    use std::{io::Write, process::Stdio};
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let mut child = Command::new(BIN)
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", wayland.dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "wayland")
        .env_remove("DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    // The reason is on stderr, where a person can find it.
    assert!(stderr.contains("--features wayland"), "{stderr}");
    let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 2);
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
}

/// Starts `command` as an MCP server, sends `requests` and returns what came back.
#[cfg(target_os = "linux")]
fn serve_mcp(
    mut command: Command,
    requests: &str,
) -> (std::process::ExitStatus, String, Vec<serde_json::Value>) {
    use std::{io::Write, process::Stdio};
    let mut child = command
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(requests.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let frames = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    (
        output.status,
        String::from_utf8(output.stderr).unwrap(),
        frames,
    )
}

#[cfg(target_os = "linux")]
const LIST_TOOLS: &str = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
"#;

/// `DISPLAY` unset and a `WAYLAND_DISPLAY` that nothing answers on, as in a shell
/// outside the graphical session. Before sessions were detected this started.
#[cfg(target_os = "linux")]
#[test]
fn mcp_still_starts_when_the_only_display_is_dead() {
    let runtime = tempfile::tempdir().unwrap();
    let home = tempfile::tempdir().unwrap();
    let mut command = Command::new(BIN);
    command
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", runtime.path())
        .env("WAYLAND_DISPLAY", "wayland-gone")
        .env_remove("DISPLAY")
        .env_remove("DESKDIVE_SESSION");
    let (status, stderr, frames) = serve_mcp(command, LIST_TOOLS);
    assert!(status.success(), "{stderr}");
    assert!(stderr.contains("wayland-gone"), "{stderr}");
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
}

/// Without its capture helper a live compositor cannot be captured. That is a
/// reason to start without a desktop (as before there was a Wayland path),
/// unless the user named Wayland, in which case they should hear it failed.
#[cfg(target_os = "linux")]
#[test]
fn a_wayland_backend_that_cannot_start_only_stops_mcp_when_it_was_asked_for() {
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let empty_path = tempfile::tempdir().unwrap();
    let command = |extra: &[&str]| {
        let mut command = Command::new(BIN);
        command
            .arg("mcp")
            .args(extra)
            .env("HOME", home.path())
            .env("PATH", empty_path.path())
            .env("XDG_RUNTIME_DIR", wayland.dir.path())
            .env("WAYLAND_DISPLAY", "wayland-test")
            .env("XDG_SESSION_TYPE", "wayland")
            .env_remove("DISPLAY")
            .env_remove("DESKDIVE_SESSION")
            .env_remove("XDG_CURRENT_DESKTOP")
            .env_remove("XDG_DATA_HOME")
            .env_remove("DBUS_SESSION_BUS_ADDRESS")
            .env_remove("DESKTOP_SESSION")
            .env_remove("KDE_FULL_SESSION")
            .env_remove("HYPRLAND_INSTANCE_SIGNATURE")
            .env_remove("SWAYSOCK")
            .env_remove("WAYLAND_SOCKET");
        command
    };
    // Detected: carries on with conversation and tool discovery.
    let (status, stderr, frames) = serve_mcp(command(&[]), LIST_TOOLS);
    assert!(status.success(), "{stderr}");
    assert!(
        stderr.contains("Desktop actions are unavailable"),
        "{stderr}"
    );
    assert!(!frames[1]["result"]["tools"].as_array().unwrap().is_empty());
    // Named: fails, and says why. A build without Wayland and one without
    // its capture helper have different reasons.
    let (status, stderr, frames) = serve_mcp(command(&["--session", "wayland"]), LIST_TOOLS);
    assert_eq!(status.code(), Some(1), "{stderr}");
    assert!(frames.is_empty());
    let reason = if cfg!(feature = "wayland") {
        "grim"
    } else {
        "--features wayland"
    };
    assert!(stderr.contains(reason), "{stderr}");
}

/// A nested compositor beside the real X server used to work, because DeskDive
/// simply used `DISPLAY`. With nobody to ask it must still do so.
#[cfg(target_os = "linux")]
#[test]
fn an_ambiguous_session_without_anyone_to_ask_still_drives_x11() {
    use std::{io::Write, process::Stdio};
    let wayland = fake_wayland();
    let home = tempfile::tempdir().unwrap();
    let Some((display, mut bin)) = isolated_display() else {
        return;
    };
    let mut child = bin
        .arg("mcp")
        .env("HOME", home.path())
        .env("XDG_RUNTIME_DIR", wayland.dir.path())
        .env("WAYLAND_DISPLAY", "wayland-test")
        .env("XDG_SESSION_TYPE", "x11")
        .env("DISPLAY", format!(":{}", display.number))
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child
        .stdin
        .take()
        .unwrap()
        .write_all(
            br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
"#,
        )
        .unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    // It says what it did and how to be explicit, instead of doing it silently.
    assert!(stderr.contains("Using X11"), "{stderr}");
    assert!(stderr.contains("--session"), "{stderr}");
    let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert!(frames[1]["result"].get("structuredContent").is_none());
    let obs: serde_json::Value =
        serde_json::from_str(frames[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
}

/// Like [`on_a_terminal`], answering whatever is asked with `input`. Also
/// returns the exit code.
#[cfg(target_os = "linux")]
fn on_a_terminal_answering(
    args: &str,
    env: &[(&str, &str)],
    input: &str,
) -> Option<(Option<i32>, String)> {
    use std::{io::Write, process::Stdio};
    let mut command = Command::new("script");
    command
        .args(["-qefc", &format!("'{BIN}' {args}"), "/dev/null"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("XDG_SESSION_TYPE");
    for (key, value) in env {
        command.env(key, value);
    }
    let mut child = match command.spawn() {
        Ok(child) => child,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return None,
        Err(e) => panic!("{e}"),
    };
    // Dropping stdin ends the input, so a command that keeps reading stops.
    child
        .stdin
        .take()
        .unwrap()
        .write_all(input.as_bytes())
        .unwrap();
    let output = child.wait_with_output().unwrap();
    // Some sandboxes have no pseudo-terminals at all.
    if String::from_utf8_lossy(&output.stderr).contains("failed to create pseudo-terminal") {
        return None;
    }
    Some((
        output.status.code(),
        format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        ),
    ))
}

/// A typo is the user's to fix. Asking which server they meant would hide it,
/// and at a terminal it used to do exactly that.
#[cfg(target_os = "linux")]
#[test]
fn a_mistyped_session_is_an_error_on_a_terminal_too() {
    assert!(!BIN.contains('\''));
    let home = tempfile::tempdir().unwrap();
    let env = [
        ("HOME", home.path().to_str().unwrap()),
        ("DESKDIVE_SESSION", "mir"),
    ];
    let Some((code, output)) = on_a_terminal_answering("run --text-only", &env, "1\n\n") else {
        eprintln!("Skipping the terminal check because `script` is unavailable.");
        return;
    };
    assert_eq!(code, Some(1), "{output}");
    assert!(!output.contains("Which one are you using?"), "{output}");
    assert!(
        output.contains("'mir'") && output.contains("--session"),
        "{output}"
    );
}

/// Picking Wayland at the prompt in a build that cannot drive it used to save
/// the answer and then exit 1, even for `run --headless`, which needs no desktop.
#[cfg(all(target_os = "linux", not(feature = "wayland")))]
#[test]
fn picking_wayland_at_the_prompt_in_a_build_without_it_leaves_run_headless_working() {
    assert!(!BIN.contains('\''));
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let Some((display, _)) = isolated_display() else {
        return;
    };
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let xserver = format!(":{}", display.number);
    let env = [
        ("HOME", home.path().to_str().unwrap()),
        ("XDG_RUNTIME_DIR", runtime.as_str()),
        ("WAYLAND_DISPLAY", "wayland-test"),
        ("XDG_SESSION_TYPE", "x11"),
        ("DISPLAY", xserver.as_str()),
    ];
    let Some((code, output)) =
        on_a_terminal_answering("run --headless --text-only", &env, "1\ny\n")
    else {
        eprintln!("Skipping the terminal check because `script` is unavailable.");
        return;
    };
    assert!(output.contains("Which one are you using?"), "{output}");
    assert_eq!(code, Some(0), "{output}");
    assert!(output.contains("--features wayland"), "{output}");
    let saved = home.path().join(".config/deskdive/session");
    assert_eq!(std::fs::read_to_string(saved).unwrap(), "wayland\n");
    // The hint must be something that runs: a bare `deskdive --forget-session`
    // is a usage error because a subcommand is required.
    assert!(output.contains("deskdive run --forget-session"), "{output}");
    let bare = Command::new(BIN).arg("--forget-session").output().unwrap();
    assert_eq!(bare.status.code(), Some(2));
    let hinted = Command::new(BIN)
        .args(["run", "--forget-session", "--help"])
        .output()
        .unwrap();
    assert_eq!(hinted.status.code(), Some(0));
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_never_prompts_on_a_terminal_when_the_session_is_ambiguous() {
    assert!(!BIN.contains('\''));
    let home = tempfile::tempdir().unwrap();
    let wayland = fake_wayland();
    let Some((display, _)) = isolated_display() else {
        return;
    };
    // A compositor and an X server both answer, and XDG_SESSION_TYPE disagrees
    // with the compositor: detection cannot decide and would normally ask.
    let runtime = wayland.dir.path().to_str().unwrap().to_string();
    let xserver = format!(":{}", display.number);
    let env = [
        ("HOME", home.path().to_str().unwrap()),
        ("XDG_RUNTIME_DIR", runtime.as_str()),
        ("WAYLAND_DISPLAY", "wayland-test"),
        ("XDG_SESSION_TYPE", "x11"),
        ("DISPLAY", xserver.as_str()),
    ];
    // Control: an interactive command on the same terminal does ask.
    let Some(run) = on_a_terminal("run --text-only", &env) else {
        eprintln!("Skipping the terminal check because `script` is unavailable.");
        return;
    };
    assert!(run.contains("Which one are you using?"), "{run}");
    // MCP stays silent, because stdin carries the protocol, and says how to choose.
    let mcp = on_a_terminal("mcp", &env).unwrap();
    assert!(!mcp.contains("Which one are you using?"), "{mcp}");
    assert!(mcp.contains("--session"), "{mcp}");
}

#[cfg(target_os = "linux")]
struct Display {
    server: std::process::Child,
    number: u16,
}

/// Xvfb writes its pid into the lock file of the display number it owns.
#[cfg(target_os = "linux")]
fn lock_owner(number: u16) -> Option<u32> {
    std::fs::read_to_string(format!("/tmp/.X{number}-lock"))
        .ok()?
        .trim()
        .parse()
        .ok()
}

#[cfg(target_os = "linux")]
impl Display {
    /// False while another server holds the number, as when this one lost a race.
    fn owns_number(&self) -> bool {
        lock_owner(self.number) == Some(self.server.id())
    }
}

#[cfg(target_os = "linux")]
impl Drop for Display {
    fn drop(&mut self) {
        use std::{process::Stdio, time::Duration};
        let mut exited = self.server.try_wait().ok().flatten().is_some();
        if !exited {
            // Ask first: on SIGTERM Xvfb removes its own lock file and socket.
            // `Child::kill` is SIGKILL, which leaves both behind. Only signal a
            // child that has not been reaped, so a recycled pid is never hit.
            let asked = Command::new("kill")
                .args(["-TERM", &self.server.id().to_string()])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|status| status.success());
            for _ in 0..100 {
                exited = self.server.try_wait().ok().flatten().is_some();
                if exited || !asked {
                    break;
                }
                std::thread::sleep(Duration::from_millis(20));
            }
        }
        if !exited {
            let _ = self.server.kill();
            let _ = self.server.wait();
        }
        // After SIGKILL (or a server that died on its own) clean up what it left
        // behind, but only when the lock names this server: after losing a race
        // the files belong to the winner.
        if self.owns_number() {
            let _ = std::fs::remove_file(format!("/tmp/.X{}-lock", self.number));
            let _ = std::fs::remove_file(format!("/tmp/.X11-unix/X{}", self.number));
        }
    }
}

/// Display numbers below this belong to real desktops: the login manager's X
/// server, and the XWayland that Wayland compositors start on :0 or :1. Test
/// servers must never be given a number a person could be using. `xvfb-run -a`
/// counts down from :99, so this range stays clear of it too.
#[cfg(target_os = "linux")]
const PRIVATE_DISPLAYS: std::ops::RangeInclusive<u16> = 50..=98;

#[cfg(target_os = "linux")]
fn isolated_display() -> Option<(Display, Command)> {
    use std::{
        io::Read, os::unix::net::UnixStream, path::Path, process::Stdio, sync::Mutex,
        time::Duration,
    };
    // Tests run in parallel threads. Serialize claiming a number so two of
    // them cannot race for the same one.
    static CLAIM: Mutex<()> = Mutex::new(());
    let _claim = CLAIM.lock().unwrap_or_else(|e| e.into_inner());

    // Never `Xvfb -displayfd`: it picks the first free number, and on a Wayland
    // desktop that can be :1. Xvfb then replaces the compositor's XWayland
    // socket, and every new X11 app fails to start until the next login.
    for number in PRIVATE_DISPLAYS.rev() {
        let socket = format!("/tmp/.X11-unix/X{number}");
        if Path::new(&format!("/tmp/.X{number}-lock")).exists() || Path::new(&socket).exists() {
            continue;
        }
        let server = Command::new("Xvfb")
            .args([
                &format!(":{number}")[..],
                "-nolisten",
                "tcp",
                // Keep the display alive between the readiness probe and the
                // first X client, and retain window atoms after that client exits.
                "-noreset",
                "-screen",
                "0",
                "800x480x24",
            ])
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn();
        if matches!(&server, Err(e) if e.kind() == std::io::ErrorKind::NotFound) {
            eprintln!("Skipping the isolated X11 check because Xvfb is unavailable.");
            return None;
        }
        let mut display = Display {
            server: server.unwrap(),
            number,
        };
        for _ in 0..400 {
            if display.owns_number() && UnixStream::connect(&socket).is_ok() {
                let mut command = Command::new(BIN);
                // The outer desktop may be Wayland, and it would win detection over
                // this X server. These tests are about X11, so say so.
                command
                    .env("DESKDIVE_SESSION", "x11")
                    .env("DISPLAY", format!(":{number}"));
                return Some((display, command));
            }
            if let Some(status) = display.server.try_wait().unwrap() {
                // Another process claimed the number between our check and the
                // spawn, and the server refused to start. Try the next one.
                if lock_owner(number).is_some_and(|pid| pid != display.server.id()) {
                    break;
                }
                let mut why = String::new();
                if let Some(mut stderr) = display.server.stderr.take() {
                    let _ = stderr.read_to_string(&mut why);
                }
                panic!("Xvfb :{number} exited with {status} before it was ready: {why}");
            }
            std::thread::sleep(Duration::from_millis(25));
        }
        if display.server.try_wait().unwrap().is_none() {
            panic!("Xvfb :{number} did not accept connections within 10 seconds");
        }
    }
    panic!("no free private X display number in {PRIVATE_DISPLAYS:?}");
}

#[cfg(target_os = "linux")]
#[test]
fn isolated_displays_use_the_private_range_and_never_touch_anothers_files() {
    use std::{os::unix::net::UnixStream, path::Path, process::Stdio};
    let Some((winner, _)) = isolated_display() else {
        return;
    };
    let number = winner.number;
    assert!(PRIVATE_DISPLAYS.contains(&number), "{number}");
    assert!(winner.owns_number());

    // A second server for the same number refuses to start, like the loser of
    // a real race. Dropping it must leave the winner's files and server alone.
    let loser = Command::new("Xvfb")
        .args([&format!(":{number}")[..], "-nolisten", "tcp"])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut loser = Display {
        server: loser,
        number,
    };
    assert!(!loser.server.wait().unwrap().success());
    assert!(!loser.owns_number());
    drop(loser);
    assert!(Path::new(&format!("/tmp/.X{number}-lock")).exists());
    assert!(UnixStream::connect(format!("/tmp/.X11-unix/X{number}")).is_ok());

    // Dropping the owner releases the number. Tests run in parallel, so a
    // sibling may claim the same number the instant it is free; compare owners
    // instead of asserting that the files are gone.
    let owner = winner.server.id();
    drop(winner);
    assert_ne!(lock_owner(number), Some(owner));
}

#[cfg(target_os = "linux")]
#[test]
fn files_left_by_a_killed_server_are_removed_when_its_display_is_dropped() {
    let Some((mut display, _)) = isolated_display() else {
        return;
    };
    let (number, owner) = (display.number, display.server.id());
    // SIGKILL gives the server no chance to clean up after itself.
    display.server.kill().unwrap();
    display.server.wait().unwrap();
    assert_eq!(lock_owner(number), Some(owner), "SIGKILL leaves the lock");
    drop(display);
    assert_ne!(lock_owner(number), Some(owner));
}

#[cfg(target_os = "linux")]
#[test]
fn headless_mcp_can_observe_without_creating_hud_windows() {
    use x11rb::protocol::xproto::ConnectionExt;

    let Some((display, mut command)) = isolated_display() else {
        return;
    };
    command.args(["mcp", "--headless"]);
    let requests = r#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
"#;
    let (status, stderr, frames) = serve_mcp(command, requests);
    assert!(status.success(), "{stderr}");
    let obs: serde_json::Value =
        serde_json::from_str(frames[1]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
    let (conn, _) = x11rb::connect(Some(&format!(":{}", display.number))).unwrap();
    let canvas = conn
        .intern_atom(true, b"_DESKDIVE_CANVAS")
        .unwrap()
        .reply()
        .unwrap();
    assert_eq!(canvas.atom, x11rb::NONE);
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_binary_reserves_every_stdout_line_for_json_rpc() {
    use std::{io::Write, process::Stdio};
    let Some((_display, mut bin)) = isolated_display() else {
        return;
    };
    let mut child = bin
        .arg("mcp")
        .env("RUST_LOG", "trace")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","method":"notifications/initialized"}
{"jsonrpc":"2.0","id":2,"method":"tools/list"}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_observe","arguments":{"max_size":[80,48]}}}
{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"session_status"}}
"#).unwrap();
    let output = child.wait_with_output().unwrap();
    let stderr = String::from_utf8(output.stderr).unwrap();
    assert!(output.status.success(), "{stderr}");
    assert!(stderr.contains("MCP"), "Expected tracing on stderr");
    let frames: Vec<serde_json::Value> = String::from_utf8(output.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 4);
    for (index, response) in frames.iter().enumerate() {
        assert_eq!(response["jsonrpc"], "2.0");
        assert_eq!(response["id"], index + 1);
    }
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "deskdive");
    assert!(
        frames[1]["result"]["tools"]
            .as_array()
            .unwrap()
            .iter()
            .any(|t| t["name"] == "desktop_act")
    );
    assert!(frames[2]["result"].get("structuredContent").is_none());
    let obs: serde_json::Value =
        serde_json::from_str(frames[2]["result"]["content"][0]["text"].as_str().unwrap()).unwrap();
    assert_eq!(obs["width"], 80);
    assert_eq!(frames[3]["result"]["structuredContent"]["state"], "ready");
}

#[cfg(target_os = "linux")]
#[test]
fn bench_writes_real_capture_reports_and_only_runs_gui_when_requested() {
    for gui in [false, true] {
        // A provisioned Xvfb can include a real window manager. Never opt in
        // to actuating on the caller's display based on DISPLAY alone.
        let (_display, mut command, width) = if let Ok(pid) = std::env::var("DESKDIVE_XVFB_PID") {
            let pid = pid.parse::<u32>().unwrap();
            let display = std::env::var("DISPLAY").unwrap();
            let number = display.strip_prefix(':').unwrap().parse::<u16>().unwrap();
            assert_ne!(number, 0);
            let lock = std::fs::read_to_string(format!("/tmp/.X{number}-lock")).unwrap();
            assert_eq!(lock.trim().parse::<u32>().unwrap(), pid);
            assert_eq!(
                std::fs::read_to_string(format!("/proc/{pid}/comm"))
                    .unwrap()
                    .trim(),
                "Xvfb"
            );
            let mut command = Command::new(BIN);
            command.env("DESKDIVE_SESSION", "x11");
            (None, command, 1280)
        } else {
            let Some((display, command)) = isolated_display() else {
                return;
            };
            (Some(display), command, 800)
        };
        let dir = tempfile::tempdir().unwrap();
        let out = dir.path().join("reports");
        command.args(["bench", "--json", "--output"]).arg(&out);
        if gui {
            command.arg("--gui");
        }
        let result = command.output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let samples = std::fs::read_to_string(out.join("samples.jsonl")).unwrap();
        let rows: Vec<serde_json::Value> = samples
            .lines()
            .map(|line| serde_json::from_str(line).unwrap())
            .collect();
        assert_eq!(
            rows.iter()
                .filter(|r| r["metric"] == "capture"
                    && r["width"] == width
                    && r["latency_ms"].is_number())
                .count(),
            20
        );
        let tasks: Vec<_> = rows.iter().filter(|r| r["metric"] == "os_gui_20").collect();
        if gui {
            assert_eq!(tasks.len(), 20);
            assert!(tasks.iter().all(|t| t["status"] == "passed"), "{tasks:?}");
        } else {
            assert_eq!(tasks[0]["status"], "skipped");
        }
        assert!(
            std::fs::read_to_string(out.join("summary.csv"))
                .unwrap()
                .contains("p95_ms")
        );
        let summary: serde_json::Value =
            serde_json::from_slice(&std::fs::read(out.join("summary.json")).unwrap()).unwrap();
        assert_eq!(
            serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(),
            summary
        );
        assert!(
            summary
                .as_array()
                .unwrap()
                .iter()
                .any(|r| r["metric"] == "capture" && r["passed"] == 20)
        );
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn run_text_prompt_without_a_display_waits_for_the_reply_at_eof() {
    use std::{process::Stdio, time::Duration};
    use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let home = tempfile::tempdir().unwrap();
    let file = home.path().join("routes.toml");
    std::fs::write(
        &file,
        format!(
            r#"
[routing]
speech = "mic"
brain = "chat"
motor = "direct"
verify = "os"
[profiles.mic]
adapter = "openai-stt"
api_key_env = "MISSING_MIC_KEY"
[profiles.chat]
adapter = "openai-compat"
endpoint = "http://{}/v1"
"#,
            listener.local_addr().unwrap()
        ),
    )
    .unwrap();
    let server = tokio::spawn(async move {
        let mut client = BufReader::new(listener.accept().await.unwrap().0);
        let mut size = None;
        loop {
            let mut field = String::new();
            assert!(client.read_line(&mut field).await.unwrap() > 0);
            if field == "\r\n" {
                break;
            }
            if let Some(value) = field.to_lowercase().strip_prefix("content-length: ") {
                size = Some(value.trim().parse::<usize>().unwrap());
            }
        }
        let mut body = vec![0; size.unwrap()];
        client.read_exact(&mut body).await.unwrap();
        let request: serde_json::Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(request["messages"][0]["content"], "hello");
        let stream = concat!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"I am \"}}]}\n\n",
            "data: {\"choices\":[{\"delta\":{\"content\":\"ready.\"},\"finish_reason\":\"stop\"}]}\n\n",
        );
        client.write_all(stream.as_bytes()).await.unwrap();
    });
    let child = tokio::process::Command::new(BIN)
        .kill_on_drop(true)
        .args([
            "run",
            "--text-only",
            "--headless",
            "--prompt",
            "hello",
            "--config",
        ])
        .arg(file)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .env_remove("MISSING_MIC_KEY")
        .env("HOME", home.path())
        .stdin(Stdio::null())
        .output();
    let output = tokio::time::timeout(Duration::from_secs(8), child)
        .await
        .unwrap()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    server.await.unwrap();
    assert_eq!(
        String::from_utf8(output.stdout).unwrap().trim(),
        "I am ready."
    );
}

#[test]
fn invalid_config_is_rejected_before_initialization_on_every_command() {
    let root = tempfile::tempdir().unwrap();
    let path = root.path().join("invalid.toml");
    std::fs::write(
        &path,
        "[routing]\nbrain = 'private-sentinel'\nunknown = true\n",
    )
    .unwrap();
    for command in ["run", "bench", "mcp", "doctor"] {
        let mut child = Command::new(BIN);
        child.args([command, "--config"]).arg(&path);
        if command == "bench" {
            child.arg("--output").arg(root.path().join("reports"));
        }
        let result = child.output().unwrap();
        assert!(!result.status.success() && result.stdout.is_empty());
        let error = String::from_utf8(result.stderr).unwrap();
        assert!(error.contains("Routing TOML error") && !error.contains("private-sentinel"));
    }
}

#[cfg(target_os = "linux")]
#[test]
fn mcp_without_a_display_allows_discovery_and_refuses_desktop_actions() {
    use std::{io::Write, process::Stdio};
    let mut child = Command::new(BIN)
        .arg("mcp")
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    child.stdin.take().unwrap().write_all(br#"{"jsonrpc":"2.0","id":1,"method":"initialize"}
{"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"desktop_observe"}}
{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"desktop_act","arguments":{"action":"clear"}}}
"#).unwrap();
    let result = child.wait_with_output().unwrap();
    assert!(result.status.success());
    let frames: Vec<serde_json::Value> = String::from_utf8(result.stdout)
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect();
    assert_eq!(frames.len(), 3);
    assert_eq!(frames[0]["result"]["serverInfo"]["name"], "deskdive");
    for frame in &frames[1..] {
        assert_eq!(frame["error"]["code"], -32000);
    }
}

#[cfg(target_os = "linux")]
#[tokio::test]
async fn quit_exits_while_the_input_pipe_is_still_open() {
    use std::process::Stdio;
    use tokio::io::AsyncWriteExt;
    let mut child = tokio::process::Command::new(BIN)
        .args(["run", "--headless", "--text-only"])
        .kill_on_drop(true)
        .env_remove("DISPLAY")
        .env_remove("WAYLAND_DISPLAY")
        .env_remove("DESKDIVE_SESSION")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut input = child.stdin.take().unwrap();
    input.write_all(b"Quit\n").await.unwrap();
    let status = tokio::time::timeout(std::time::Duration::from_secs(4), child.wait())
        .await
        .unwrap()
        .unwrap();
    assert!(status.success());
}

#[test]
fn hud_scale_is_finite_bounded_and_explicit_even_at_one() {
    for value in ["0.5", "1", "3.0", "0", "-1", "NaN", "inf", "3.5"] {
        let output = Command::new(BIN)
            .env_remove("DISPLAY")
            .args(["mcp", "--print-config", "--hud-scale", value])
            .output()
            .unwrap();
        assert_eq!(
            output.status.success(),
            matches!(value, "0.5" | "1" | "3.0"),
            "{value}"
        );
        if output.status.success() {
            let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
            let cmd = &config["mcp"]["servers"]["deskdive"]["command"];
            assert_eq!(cmd[2], "--hud-scale");
            assert_eq!(cmd[3], value.parse::<f32>().unwrap().to_string());
        }
    }
}

#[cfg(target_os = "linux")]
#[test]
fn printed_hud_options_preserve_session_and_config_without_a_display() {
    let output = Command::new(BIN)
        .env_remove("DISPLAY")
        .args([
            "mcp",
            "--print-config",
            "--headless",
            "--config",
            "missing.toml",
            "--session",
            "x11",
            "--hud-top-offset",
            "76",
            "--hud-scale",
            "1.25",
        ])
        .output()
        .unwrap();
    assert!(output.status.success());
    let config: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(
        config["mcp"]["servers"]["deskdive"]["command"],
        serde_json::json!([
            std::fs::canonicalize(BIN).unwrap(),
            "mcp",
            "--headless",
            "--session",
            "x11",
            "--config",
            std::path::absolute("missing.toml").unwrap(),
            "--hud-top-offset",
            "76",
            "--hud-scale",
            "1.25"
        ])
    );
}
