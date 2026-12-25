mod common;

use std::path::Path;
use std::process::Output;

/// Stops the background serve even when an assertion fails.
struct StopServe<'a>(&'a Path);

impl Drop for StopServe<'_> {
    fn drop(&mut self) {
        let _ = common::run_ezpm(self.0, &["serve", "stop"]);
    }
}

fn set_place_ids(dir: &Path, ids: serde_json::Value) {
    let path = dir.join("default.project.json");
    let mut project: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&path).unwrap()).unwrap();
    project["servePlaceIds"] = ids;
    std::fs::write(path, project.to_string()).unwrap();
}

fn studio(dir: &Path, args: &[&str]) -> Output {
    let args = [&["--json", "studio"], args].concat();
    common::run_ezpm_with_env(dir, &args, [("EZPM_STUDIO_PATH", common::ezpm_bin())])
}

#[test]
fn background_serve_starts_once_reports_itself_and_stops() {
    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    let json = |args: &[&str]| {
        let output = common::run_ezpm(dir.path(), args);
        common::assert_success(&output);
        common::json_document(&output)
    };

    assert_eq!(json(&["--json", "serve", "status"])["running"], false);

    let started = json(&["--json", "serve", "start", "--port", "44878"]);
    assert_eq!(started["started"], true, "{started}");
    assert_eq!(started["ready"], true);
    assert_eq!(started["rojo_answers"], true);
    assert_eq!(started["port"], 44878);
    let source = std::fs::read_to_string(dir.path().join("src/client/init.luau")).unwrap();
    assert!(source.contains("@game/ReplicatedStorage/Shared/util"));
    assert_eq!(
        std::fs::read_to_string(dir.path().join(".ezpm/.gitignore")).unwrap(),
        "*\n"
    );

    let again = json(&["--json", "serve", "start"]);
    assert_eq!(again["started"], false);
    assert_eq!(again["pid"], started["pid"]);

    let other_port = common::run_ezpm(dir.path(), &["--json", "serve", "start", "--port", "44879"]);
    common::assert_exit(&other_port, 1);

    let status = json(&["--json", "serve", "status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["studio_connected"], false);
    let log = std::fs::read_to_string(status["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("\"event\":\"ready\""), "{log}");

    assert_eq!(json(&["--json", "serve", "stop"])["stopped"], true);
    assert_eq!(json(&["--json", "serve", "status"])["running"], false);
    assert_eq!(json(&["--json", "serve", "stop"])["stopped"], false);
    #[cfg(unix)]
    assert!(
        ezpm::services::port::is_available(44878),
        "Rojo outlived the serve that started it"
    );
}

#[test]
fn background_serve_passes_on_why_it_could_not_start() {
    let dir = common::create_project();
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = listener.local_addr().unwrap().port();

    let output = common::run_ezpm(
        dir.path(),
        &["--json", "serve", "start", "--port", &port.to_string()],
    );

    common::assert_exit(&output, 1);
    let message = common::json_document(&output)["error"]["message"].to_string();
    assert!(message.contains("already in use"), "{message}");
}

#[test]
fn studio_opens_only_places_the_project_lists() {
    let dir = common::create_project();
    let error = |args: &[&str], code: i32| {
        let output = studio(dir.path(), args);
        common::assert_exit(&output, code);
        common::json_document(&output)["error"].to_string()
    };

    assert!(error(&[], 1).contains("servePlaceIds"));
    set_place_ids(dir.path(), serde_json::json!([11, 22]));
    assert!(error(&["--place", "33"], 1).contains("33 is not in servePlaceIds"));
    assert!(error(&[], 2).contains("11, 22"));
    assert!(
        !dir.path().join(".ezpm").exists(),
        "a refused place must not start serve"
    );
}

#[test]
fn studio_opens_a_local_file_and_says_it_is_not_connected() {
    let dir = common::create_project();
    std::fs::write(
        dir.path().join("ezpm.toml"),
        "[serve]\nport = 44880\n[aliases]\nShared = \"src/shared/\"\n",
    )
    .unwrap();
    std::fs::write(dir.path().join("game.rbxl"), "").unwrap();
    let _stop = StopServe(dir.path());

    let output = studio(dir.path(), &["--file", "game.rbxl", "--wait", "0"]);

    common::assert_success(&output);
    let document = common::json_document(&output);
    assert_eq!(document["opened"], true);
    assert_eq!(document["connected"], false);
    assert_eq!(document["serve"]["port"], 44880);
    assert!(document["hint"].as_str().unwrap().contains("Connect"));
}
