use std::{
    fs,
    path::Path,
    process::{Command, Output},
};

const DEFAULT: &str = "https://r2ware.dev/expfly";
const DEV: &str = "https://r2ware.smart.r2box.dev:8444/expfly";

fn target(cwd: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_takeoff"))
        .current_dir(cwd)
        .env_clear()
        .env("HOME", cwd)
        .env("PATH", cwd)
        .arg("target")
        .args(args)
        .output()
        .unwrap()
}

fn run(cwd: &Path, args: &[&str]) -> String {
    let output = target(cwd, args);
    assert!(
        output.status.success(),
        "{args:?} failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    String::from_utf8(output.stdout).unwrap()
}

fn edit(cwd: &Path, args: &[&str]) -> toml::Table {
    run(cwd, args);
    fs::read_to_string(cwd.join("project.toml"))
        .unwrap()
        .parse()
        .unwrap()
}

#[test]
fn manage_compact_targets_without_credentials_or_build_output() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path();
    let path = cwd.join("project.toml");
    assert_eq!(run(cwd, &["list"]), "");
    assert!(!path.exists());

    let project = edit(cwd, &["add", "dev", DEV]);
    assert_eq!(project["takeoff"]["dev"].as_str(), Some(DEV));
    let project = edit(cwd, &["add", "default", DEFAULT]);
    assert_eq!(project["takeoff"]["default"].as_str(), Some(DEFAULT));
    let before = fs::read(&path).unwrap();
    assert_eq!(run(cwd, &["list"]), "default\ndev\n");
    assert_eq!(fs::read(&path).unwrap(), before);

    let project = edit(cwd, &["rename", "dev", "staging.eu"]);
    assert!(project["takeoff"].get("dev").is_none());
    assert_eq!(project["takeoff"]["staging.eu"].as_str(), Some(DEV));
    let url = "https://staging.example.com/expfly";
    let project = edit(cwd, &["set-url", "staging.eu", url]);
    assert_eq!(project["takeoff"]["staging.eu"].as_str(), Some(url));
    let project = edit(cwd, &["remove", "staging.eu"]);
    assert_eq!(project["takeoff"]["default"].as_str(), Some(DEFAULT));
    assert_eq!(run(cwd, &["list"]), "default\n");
}

#[test]
fn target_commands_reject_unsupported_settings_without_rewriting_the_project() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path();
    let path = cwd.join("project.toml");
    for key in ["credential_helper", "unknown_key"] {
        let original = format!("[takeoff.dev]\n{key} = 'git-credential-secret-value'\n");
        fs::write(&path, &original).unwrap();
        for args in [&["list"][..], &["remove", "dev"]] {
            let output = target(cwd, args);
            assert!(!output.status.success(), "{args:?} accepted {key}");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(stderr.contains("project.toml"), "{stderr}");
            assert!(!stderr.contains("secret-value"), "{stderr}");
            assert_eq!(fs::read_to_string(&path).unwrap(), original);
        }
    }
}

#[test]
fn editing_an_expanded_target_preserves_other_fields_and_sections() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path();
    let path = cwd.join("project.toml");
    let shared = "# build settings\n[cdnware]\ndest = 'assets-rev' # keep\n";
    let original = format!(
        r#"{shared}
[takeoff]
default = {{ url = "https://prod.example.com", site = "prod" }}

[takeoff.dev]
url = "https://dev.example.com"
site = "old"
branch = "preview"
directory = "./dist"
api_key_env = "DEV_TOKEN"
cdn_prefixes = ["media/"]
"#
    );
    fs::write(&path, &original).unwrap();
    let before: toml::Table = original.parse().unwrap();
    let mut expected = before["takeoff"]["dev"].clone();
    let project = edit(cwd, &["rename", "dev", "qa"]);
    assert_eq!(project["takeoff"]["qa"], expected);
    assert!(project["takeoff"].get("dev").is_none());

    let project = edit(cwd, &["set-url", "qa", DEV]);
    expected["url"] = "https://r2ware.smart.r2box.dev:8444".into();
    expected["site"] = "expfly".into();
    assert_eq!(project["takeoff"]["qa"], expected);
    let project = edit(cwd, &["set-url", "qa", "https://qa.example.com"]);
    expected["url"] = "https://qa.example.com".into();
    expected.as_table_mut().unwrap().remove("site");
    assert_eq!(project["takeoff"]["qa"], expected);

    let project = edit(cwd, &["remove", "qa"]);
    assert!(project["takeoff"].get("qa").is_none());
    assert_eq!(project["takeoff"]["default"], before["takeoff"]["default"]);
    assert!(fs::read_to_string(path).unwrap().contains(shared));
}

#[test]
fn rejected_edits_leave_the_original_bytes_intact() {
    let home = tempfile::tempdir().unwrap();
    let cwd = home.path();
    let path = cwd.join("project.toml");
    let original = format!("[takeoff]\ndev = '{DEV}'\ndefault = '{DEFAULT}'\n");
    fs::write(&path, &original).unwrap();
    for args in [
        &["add", "dev", DEFAULT][..],
        &["add", "", DEV],
        &["rename", "dev", "default"],
        &["rename", "missing", "qa"],
        &["set-url", "missing", DEV],
        &["set-url", "dev", "https://secret-value@host.example/site"],
        &["remove", "missing"],
    ] {
        let output = target(cwd, args);
        assert!(!output.status.success(), "{args:?}");
        assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-value"));
        assert_eq!(fs::read_to_string(&path).unwrap(), original);
    }

    let broken = "[takeoff]\ndev = 'secret-value\n";
    fs::write(&path, broken).unwrap();
    let output = target(cwd, &["add", "qa", DEV]);
    assert!(!output.status.success());
    assert!(!String::from_utf8_lossy(&output.stderr).contains("secret-value"));
    assert_eq!(fs::read_to_string(path).unwrap(), broken);
}
