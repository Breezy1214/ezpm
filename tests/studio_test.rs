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

fn serve(dir: &Path, args: &[&str]) -> serde_json::Value {
    let output = common::run_ezpm(dir, &[&["--json", "serve"], args].concat());
    common::assert_success(&output);
    common::json_document(&output)
}

fn studio(dir: &Path, args: &[&str]) -> Output {
    let args = [&["--json", "studio"], args].concat();
    common::run_ezpm_with_env(dir, &args, [("EZPM_STUDIO_PATH", common::ezpm_bin())])
}

#[test]
fn background_serve_starts_once_reports_itself_and_stops() {
    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    let serve = |args: &[&str]| serve(dir.path(), args);

    assert_eq!(serve(&["status"])["running"], false);

    let started = serve(&["start", "--port", "44878"]);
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

    let again = serve(&["start"]);
    assert_eq!(again["started"], false);
    assert_eq!(again["pid"], started["pid"]);

    let other_port = common::run_ezpm(dir.path(), &["--json", "serve", "start", "--port", "44879"]);
    common::assert_exit(&other_port, 1);

    let status = serve(&["status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["studio_connected"], false);
    let log = std::fs::read_to_string(status["log"].as_str().unwrap()).unwrap();
    assert!(log.contains("\"event\":\"ready\""), "{log}");

    assert_eq!(serve(&["stop"])["stopped"], true);
    assert_eq!(serve(&["status"])["running"], false);
    assert_eq!(serve(&["stop"])["stopped"], false);
    #[cfg(unix)]
    assert!(
        ezpm::services::port::is_available(44878),
        "Rojo outlived the serve that started it"
    );
}

#[test]
fn serve_starts_without_scripts_and_picks_up_the_first_ones() {
    let dir = common::create_project();
    let client = dir.path().join("src/client/init.luau");
    let util = dir.path().join("src/shared/util.luau");
    std::fs::remove_file(&client).unwrap();
    std::fs::remove_file(&util).unwrap();
    let _stop = StopServe(dir.path());

    serve(dir.path(), &["start", "--port", "44881"]);

    std::fs::write(&util, "return {}\n").unwrap();
    std::fs::write(&client, "return require(\"util\")\n").unwrap();
    let fixed = ezpm::services::process::wait_for(std::time::Duration::from_secs(10), || {
        std::fs::read_to_string(&client)
            .is_ok_and(|source| source.contains("@game/ReplicatedStorage/Shared/util"))
            .then_some(())
    });
    assert!(fixed.is_some(), "the first scripts were not picked up");
}

#[test]
fn serves_started_at_once_share_one_server() {
    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    let start = || serve(dir.path(), &["start", "--port", "44882"]);

    let documents: Vec<_> = std::thread::scope(|scope| {
        let starts: Vec<_> = (0..3).map(|_| scope.spawn(start)).collect();
        starts.into_iter().map(|s| s.join().unwrap()).collect()
    });

    assert!(
        documents.iter().all(|d| d["pid"] == documents[0]["pid"]),
        "{documents:?}"
    );
    let started = documents.iter().filter(|d| d["started"] == true).count();
    assert_eq!(started, 1, "{documents:?}");
}

#[test]
fn serve_can_be_stopped_while_ezpm_toml_is_broken() {
    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    serve(dir.path(), &["start", "--port", "44883"]);
    std::fs::write(dir.path().join("ezpm.toml"), "broken = [").unwrap();

    assert_eq!(serve(dir.path(), &["status"])["running"], true);
    assert_eq!(serve(dir.path(), &["stop"])["stopped"], true);
}

#[cfg(unix)]
#[test]
fn background_serve_lets_go_of_pipes_leaked_into_the_command() {
    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    let mut start = std::process::Command::new("sh");
    start
        .args(["-c", "exec \"$0\" serve start --port 44885 9>&1"])
        .arg(common::ezpm_bin())
        .current_dir(dir.path());

    let (tx, rx) = std::sync::mpsc::channel();
    std::thread::spawn(move || tx.send(start.output().unwrap()));

    let output = rx
        .recv_timeout(std::time::Duration::from_secs(30))
        .expect("the output ends when the command does");
    common::assert_success(&output);
}

#[cfg(unix)]
#[test]
fn status_says_when_rojo_is_gone_for_good() {
    use ezpm::services::{port, process};
    use std::time::Duration;

    let dir = common::create_project();
    let _stop = StopServe(dir.path());
    serve(dir.path(), &["start", "--port", "44884"]);

    let mut killed = 0;
    for _ in 0..2 {
        let rojo = process::wait_for(Duration::from_secs(10), || {
            port::owners(44884)
                .into_iter()
                .find(|owner| owner.pid != killed)
        });
        killed = rojo.expect("Rojo is listening").pid;
        process::terminate(killed, true).unwrap();
    }
    process::wait_for(Duration::from_secs(10), || {
        port::owners(44884).is_empty().then_some(())
    })
    .expect("nothing restarts Rojo a second time");

    let status = serve(dir.path(), &["status"]);
    assert_eq!(status["running"], true);
    assert_eq!(status["rojo_answers"], false);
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
    std::fs::write(
        dir.path().join("default.project.json"),
        r#"{"name":"test","servePlaceIds":[11,22],"tree":{"$className":"DataModel"}}"#,
    )
    .unwrap();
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

    let output = studio(dir.path(), &["--file", "game.rbxl"]);

    common::assert_success(&output);
    let document = common::json_document(&output);
    assert_eq!(document["opened"], true);
    assert_eq!(document["connected"], false);
    assert_eq!(document["serve"]["port"], 44880);
    assert!(document["hint"].as_str().unwrap().contains("Connect"));
}
